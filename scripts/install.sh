#!/usr/bin/env bash
#
# One-command install for crush: checks/bootstraps a Rust toolchain, builds
# and installs crush itself (cargo build --release && cargo install
# --path .), then builds and installs every native-command crate in the
# workspace (any [workspace] member whose Cargo.toml has a
# [package.metadata.native-command] table, e.g. { namespace = "host",
# setuid = true }) system-wide, into /etc/crush/modules/<namespace> (or
# $CRUSH_SYSCONFDIR/crush/modules/<namespace>, matching the crush binary it
# just built, if that's set). A crate
# installs one command named after itself (native-procs -> procs), or every
# command its table's `commands` array lists (native-dns: query,
# query_reverse), plus its helper binary if it has one -- never setuid, in
# any tier.
#
# Run as yourself, not root/sudo. crush's own native commands always go to
# the shared, system-wide module directory, root-owned: a crate declaring
# setuid = true gets a setuid-root .exec (e.g. so $host.procs can see every
# user's processes, not just yours), every other crate a plain root-owned
# one. This script shells out to `sudo` itself for that step -- prompting
# for your password if needed -- so the whole install happens in this one
# run. Nothing is installed into your home directory; if the sudo step fails
# or is declined, the script fails. Any per-user copy of one of these
# commands left in your home module directory (e.g. by an earlier version
# of this script) is removed once its system-wide install succeeds, since a
# per-user entry shadows a system-wide one of the same name
# (crush-lang/src/modules.rs). The home module directory is only for a
# user's own extra extensions: --install puts one crate there.
#
# Security model: `cargo build` is never run as root, for ANY installation
# tier. Building a Rust project isn't inert -- it executes build.rs scripts,
# proc-macros, and anything a project-local .cargo/config.toml names
# (rustc-wrapper, custom linker) as whoever runs the build -- so the build
# always happens as an unprivileged user (see build_native_command below).
# The ONLY action this script ever performs as root is install_root_copy:
# taking an already-built binary, signature or helper file and atomically
# installing it (chown root, chmod per mode_of, then rename into place) --
# no compilation, no script execution, nothing Turing-complete runs as root.
# A --system invoked as root (whether via `sudo` or a literal root login)
# re-derives an unprivileged user to build as -- preferring $SUDO_USER when
# set, otherwise falling back to the target crate directory's own owner --
# and runs the actual build as that user via `sudo -u`/de-escalation, before
# ever touching anything as root itself.
#
# Usage:
#   scripts/install.sh [--help]
#   scripts/install.sh --install <crate-dir> --namespace <ns> [--root <dir>]
#   scripts/install.sh --system <crate-dir> --namespace <ns> [--root <dir>]
set -euo pipefail

script_name=$(basename "$0")
script_path=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/$(basename "${BASH_SOURCE[0]}")
repo_root=$(cd "$(dirname "$script_path")/.." && pwd)
root_manifest="$repo_root/Cargo.toml"

usage() {
    cat <<EOF
Usage: $script_name [--help]
   or: $script_name --install <crate-dir> --namespace <ns> [--root <dir>]
   or: $script_name --system <crate-dir> --namespace <ns> [--root <dir>]

With no arguments: checks for a Rust toolchain (bootstrapping one via
rustup if missing or too old), builds and installs crush itself, then
builds every native-command crate in the workspace and installs it
system-wide, root-owned, into /etc/crush/modules/<namespace> (setuid-root
for a crate that declares setuid = true; \$CRUSH_SYSCONFDIR replaces /etc
if set, as it does for the crush binary this builds), via sudo (which may prompt for
your password). Nothing is installed into your home directory, and any
per-user copy of one of these commands that would shadow the system-wide
one is removed. Run as yourself, not root/sudo.

--install <crate-dir> --namespace <ns> [--root <dir>]
    Builds and installs one native-command crate per-user, never setuid
    (--root defaults to \$XDG_CONFIG_HOME/crush or \$HOME/.config/crush).
    For your own extra extensions, or for development -- crush's own
    native commands belong in the system-wide directory (see above), and
    a per-user copy of one shadows the system-wide one.

--system <crate-dir> --namespace <ns> [--root <dir>]
    Builds and installs one native-command crate system-wide, root-owned
    (--root defaults to /etc/crush): its .exec setuid-root (4755) if the
    crate's [package.metadata.native-command] table says setuid = true,
    else 755. Requires running as root -- the plain run above invokes this
    under sudo for each crate. The build itself still happens as an
    unprivileged user (preferring \$SUDO_USER, else the crate directory's
    own owner) -- only the final chown/chmod/placement of the already-built
    files runs as root.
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

# The commands a native-command crate provides, one per line: its
# [package.metadata.native-command] table's `commands` array if it has one
# (e.g. native-dns: query, query_reverse), else the single command named after
# the package with a leading "native-" prefix stripped (e.g. native-procs ->
# procs). Each command has its own <command>.signature in the crate directory.
commands_of() {
    local manifest="$1/Cargo.toml" commands pkg_name
    commands=$(toml_get_array "$manifest" "package.metadata.native-command" "commands")
    if [ -n "$commands" ]; then
        printf '%s\n' "$commands"
    else
        pkg_name=$(toml_get "$manifest" "package" "name")
        printf '%s\n' "${pkg_name#native-}"
    fi
}

# The cargo bin target that implements command $2 of the crate at $1: the
# package itself for a crate without a `commands` array (today's single-command
# crates), else <package>-<command>, e.g. native-dns-query. The package prefix
# keeps bin names unique in the workspace's shared target directory.
bin_name_of() {
    local manifest="$1/Cargo.toml" pkg_name
    pkg_name=$(toml_get "$manifest" "package" "name")
    if [ -n "$(toml_get_array "$manifest" "package.metadata.native-command" "commands")" ]; then
        printf '%s-%s\n' "$pkg_name" "$2"
    else
        printf '%s\n' "$pkg_name"
    fi
}

# Dies unless $1 is a plain file name an install may create inside a module
# directory: no slash, no leading dot, no "..", nothing exotic. Guards every
# name used to build a destination path, including the helper name read from a
# signature file below.
check_file_name() {
    case "$1" in
        ""|.*|*/*|*[!A-Za-z0-9._-]*) die "refusing to install a file named '$1' -- not a plain file name" ;;
    esac
}

# Dies unless $1 is a namespace an install may create a module directory
# for: the same rules as check_file_name (so no "", ".", "..", or "/"), since
# it becomes one path component under <root>/modules.
check_namespace() {
    case "$1" in
        ""|.*|*/*|*[!A-Za-z0-9._-]*) die "refusing to install into namespace '$1' -- not a plain name (letters, digits, '.', '_', '-'; no '/', not starting with '.')" ;;
    esac
}

# The file name a crate's helper is installed as: the "helper" key of its
# commands' signature files (e.g. native-dns's query.signature names
# "dns.helper"). Prints nothing if no signature names one; dies if two name
# different helpers. This script has no JSON parser, so this is a narrow grep
# for a top-level-looking `"helper": "<name>"` pair -- enough for the in-repo
# signature files it reads, which are checked in alongside the crate (an
# escaped \"helper\" inside a help string doesn't match, since the quote
# after `helper` would be preceded by a backslash).
helper_name_of() {
    local crate_path="$1" command signature_path name helper=""
    while IFS= read -r command; do
        signature_path="$crate_path/$command.signature"
        [ -f "$signature_path" ] || continue
        name=$(grep -o '"helper"[[:space:]]*:[[:space:]]*"[^"]*"' "$signature_path" \
            | sed -E 's/^"helper"[[:space:]]*:[[:space:]]*"//; s/"$//' | head -n1)
        [ -n "$name" ] || continue
        if [ -n "$helper" ] && [ "$helper" != "$name" ]; then
            die "$crate_path: signatures name two different helpers, '$helper' and '$name' -- a crate has at most one helper, and every signature that names it must use the same file name"
        fi
        helper="$name"
    done < <(commands_of "$crate_path")
    [ -z "$helper" ] || check_file_name "$helper"
    # A helper named like a command's own files would overwrite one of them, or
    # be discovered by crush as (half of) a command itself.
    case "$helper" in
        *.exec|*.signature) die "$crate_path: helper file name '$helper' ends in .exec or .signature -- those names are reserved for commands; pick another (e.g. <namespace>.helper)" ;;
    esac
    printf '%s' "$helper"
}

# Prints the owning username of path $1, trying GNU stat's syntax first
# (Linux) and falling back to BSD stat's (macOS) -- there's no portable
# `stat` flag spelling across the two.
owner_of() {
    stat -c '%U' "$1" 2>/dev/null || stat -f '%Su' "$1" 2>/dev/null
}

# Builds one native-command crate's release binaries and locates their
# .signature files, entirely as the invoking user. This is the ONLY place in
# this script that ever invokes `cargo build` (or anything else that runs
# a crate's own build.rs/proc-macros/a project-local .cargo/config.toml's
# rustc-wrapper) -- it refuses outright to run as root, so that property
# holds everywhere else below too. On success, prints one tab-separated line
# per file to install, to stdout:
#   command<TAB><name><TAB><built binary><TAB><signature file>
# for each of the crate's commands (see commands_of), then, if the crate has a
# <package>-helper bin target,
#   helper<TAB><file name><TAB><built binary>
# where <file name> is what its signatures' "helper" key names (helper_name_of).
build_native_command() {
    local crate_path="$1"
    [ "$(id -u)" -ne 0 ] \
        || die "refusing to build $crate_path as root -- building a Rust project executes build.rs/proc-macros/a project-local .cargo/config.toml's rustc-wrapper as whoever runs the build; it must run as an unprivileged user"
    local manifest="$crate_path/Cargo.toml"
    [ -f "$manifest" ] || die "no Cargo.toml in $crate_path"
    local pkg_name
    pkg_name=$(toml_get "$manifest" "package" "name")

    info "building $pkg_name (release) as $(id -un)..."
    # Ask cargo where it put each binary rather than guessing target/release/
    # <bin>: that guess ignores a non-default target-dir and can silently
    # pick up a stale binary from an earlier build. Only bin-kind artifact
    # lines are kept; each is then looked up by its target's "name".
    local json_file bin_lines
    json_file=$(mktemp)
    cargo build --release --manifest-path "$manifest" --message-format=json-render-diagnostics >"$json_file" \
        || { rm -f "$json_file"; die "cargo build --release --manifest-path $manifest failed -- see its own output above"; }
    bin_lines=$(grep '"reason":"compiler-artifact"' "$json_file" | grep '"kind":\[[^]]*"bin"[^]]*\]' || true)
    rm -f "$json_file"
    # Prints the executable path of the bin target named $1, or nothing.
    # `|| true`: no match is a normal answer (e.g. a crate with no helper),
    # not an error -- without it, pipefail makes the assignment calling this
    # fail, which exits the whole script silently under --build-only, where
    # this function runs at top level with set -e in effect.
    executable_of() {
        { printf '%s\n' "$bin_lines" | grep -F "\"name\":\"$1\"," \
            | grep -o '"executable":"[^"]*"' | sed -E 's/^"executable":"//; s/"$//' | head -n1; } || true
    }

    local command bin_name bin_path signature_path output=""
    while IFS= read -r command; do
        check_file_name "$command"
        bin_name=$(bin_name_of "$crate_path" "$command")
        bin_path=$(executable_of "$bin_name")
        [ -n "$bin_path" ] || die "$pkg_name lists command '$command', but cargo built no \"bin\" target named $bin_name for it -- add a [[bin]] named $bin_name to $manifest"
        # Checked after the build above, not before: most crates' own
        # .signature file is a static, checked-in file that already exists
        # either way, but a crate whose output schema genuinely differs by
        # platform (e.g. native-threads, see its own build.rs) generates it
        # fresh as part of that same build -- it may not exist yet on a clean
        # checkout.
        signature_path="$crate_path/$command.signature"
        [ -f "$signature_path" ] || die "missing signature file: $signature_path (if this crate's own build.rs generates it, the build above should have just created it)"
        output+=$(printf 'command\t%s\t%s\t%s' "$command" "$bin_path" "$signature_path")$'\n'
    done < <(commands_of "$crate_path")

    local helper_name helper_path
    # `|| exit 1`: a die inside $(...) only exits that subshell, and this
    # function itself always runs inside one, where set -e is not inherited.
    helper_name=$(helper_name_of "$crate_path") || exit 1
    helper_path=$(executable_of "$pkg_name-helper")
    if [ -n "$helper_path" ]; then
        [ -n "$helper_name" ] || die "$pkg_name has a $pkg_name-helper bin target, but none of its signatures name a helper file -- add a \"helper\" key to the signatures of the commands it serves"
        output+=$(printf 'helper\t%s\t%s' "$helper_name" "$helper_path")$'\n'
    else
        [ -z "$helper_name" ] || die "$pkg_name's signatures name helper '$helper_name', but cargo built no \"bin\" target named $pkg_name-helper -- add one to $manifest"
    fi

    printf '%s' "$output"
}

# The mode each kind of installed file gets in each tier: per-user ($1 =
# user, owned by the invoking user), system-wide ($1 = system, root-owned,
# for a crate without setuid = true) or system-wide setuid ($1 = setuid,
# root-owned). A helper is 755 in EVERY tier: it is never setuid or setgid,
# whatever its command is (crush refuses to run one that is). Only a
# setuid-tier .exec gets 4755.
mode_of() {
    case "$1:$2" in
        user:exec|system:exec) echo 755 ;;
        setuid:exec) echo 4755 ;;
        user:helper|system:helper|setuid:helper) echo 755 ;;
        user:signature|system:signature|setuid:signature) echo 644 ;;
        *) die "internal error: no mode for a $2 file in the $1 tier" ;;
    esac
}

# Copies one already-built file ($1, of kind $4: exec, signature or helper)
# to <module_dir>/<dest_name>, as the invoking user -- no privilege change,
# no chown. Used for the per-user tier, where there is no privilege boundary
# to cross at all.
install_user_copy() {
    local src="$1" module_dir="$2" dest_name="$3" kind="$4"
    check_file_name "$dest_name"
    cp "$src" "$module_dir/$dest_name"
    chmod "$(mode_of user "$kind")" "$module_dir/$dest_name"
}

# The ONLY code in this script that ever runs as root, and the only
# privileged step at all: takes one already-built file ($1, of kind $4:
# exec, signature or helper -- built unprivileged, see build_native_command
# above) and installs it as <module_dir>/<dest_name>, root-owned, with the
# mode its root-owned tier ($5: system or setuid) gives its kind (mode_of:
# an .exec is 4755 in the setuid tier, 755 in the system one; a .signature
# 644 and a helper 755 -- never setuid -- in both), atomically. Never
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
install_root_copy() {
    local src="$1" module_dir="$2" dest_name="$3" kind="$4" tier="$5"
    check_file_name "$dest_name"
    case "$tier" in
        system|setuid) ;;
        *) die "internal error: install_root_copy called for the $tier tier" ;;
    esac
    local mode tmp
    mode=$(mode_of "$tier" "$kind")
    tmp=$(mktemp "$module_dir/.$dest_name.XXXXXX")
    cp "$src" "$tmp"
    # Owner only, not "root:root" -- not every platform has a group named
    # "root" (macOS's is "wheel"). The modes above already exclude
    # group/other write, so the group doesn't need to be root.
    chown root "$tmp"
    chmod "$mode" "$tmp"
    mv -f "$tmp" "$module_dir/$dest_name"
}

# Installs one file in tier $5 (user, system or setuid): install_user_copy
# for the per-user tier, install_root_copy for both root-owned ones.
install_copy() {
    if [ "$5" = user ]; then
        install_user_copy "$1" "$2" "$3" "$4"
    else
        install_root_copy "$1" "$2" "$3" "$4" "$5"
    fi
}

# Installs everything build_native_command's output ($1) lists into
# $module_dir ($2) in tier $3 (user, system or setuid; see install_copy):
# each command's <name>.exec and <name>.signature, then the helper, if any,
# under its own file name. Exec before signature, as always. $4 is the
# namespace, $5 a suffix for the log lines.
install_build_output() {
    local build_output="$1" module_dir="$2" tier="$3" namespace="$4" note="$5"
    local kind name bin_path signature_path count=0
    while IFS=$'\t' read -r kind name bin_path signature_path; do
        [ -n "$kind" ] || continue
        [ -n "$bin_path" ] && [ -f "$bin_path" ] \
            || die "internal error: the build did not report a usable binary path for $kind $name"
        case "$kind" in
            command)
                [ -n "$signature_path" ] && [ -f "$signature_path" ] \
                    || die "internal error: the build did not report a usable signature path for $name"
                install_copy "$bin_path" "$module_dir" "$name.exec" exec "$tier"
                install_copy "$signature_path" "$module_dir" "$name.signature" signature "$tier"
                info "installed \$$namespace.$name -> $module_dir/$name.exec$note"
                count=$((count + 1))
                ;;
            helper)
                install_copy "$bin_path" "$module_dir" "$name" helper "$tier"
                info "installed helper -> $module_dir/$name (never setuid)"
                ;;
            *) die "internal error: unexpected build output line kind '$kind'" ;;
        esac
    done <<<"$build_output"
    [ "$count" -gt 0 ] || die "internal error: the build reported no commands to install"
}

# Builds (as the invoking user) and installs one native-command crate
# per-user, no privilege change involved anywhere.
install_user() {
    local crate_path="$1" namespace="$2" root="$3"
    check_namespace "$namespace"
    # Mirrors crush's own per-user config-dir resolution (config_dir() in
    # crush-lang/src/interactive/mod.rs).
    [ -n "$root" ] || root="${XDG_CONFIG_HOME:-$HOME/.config}/crush"
    [ "$(basename "$root")" != "modules" ] \
        || die "--root ($root) looks like a modules/ directory -- pass the directory that contains modules/ instead"
    local module_dir build_output
    module_dir="$root/modules/$namespace"
    mkdir -p "$module_dir" || die "could not create $module_dir -- check you have write access to $root"

    build_output=$(build_native_command "$crate_path") || die "build failed -- see its own output above"
    install_build_output "$build_output" "$module_dir" user "$namespace" ""
}

# Creates directory $1 and any missing ancestors, root-owned (as root) and
# mode 755 whatever the umask, for a system-wide install. Directories that
# already exist keep their mode -- an admin may have chosen it deliberately
# -- but one that isn't world-readable and searchable (o+rx) gets a warning,
# since crush run by anyone but root then can't see the commands in it.
make_system_dirs() {
    local dir="$1" missing=() d
    d="$dir"
    while [ ! -e "$d" ]; do
        missing=("$d" "${missing[@]+"${missing[@]}"}")
        d=$(dirname "$d")
    done
    for d in "${missing[@]+"${missing[@]}"}"; do
        mkdir -m 755 "$d" || die "could not create $d"
    done
    d="$dir"
    while :; do
        if [ -d "$d" ] && [ -z "$(find -H "$d" -maxdepth 0 -perm -005)" ]; then
            info "warning: $d is not world-readable/searchable (o+rx) -- crush run by anyone but root won't see the commands installed under it; fix with: chmod o+rx $(printf '%q' "$d")"
        fi
        [ "$d" != / ] && [ "$d" != . ] || break
        d=$(dirname "$d")
    done
}

# Prints a command line, ready to paste into a shell, that runs --system
# for crate $1, namespace $2, root $3 under sudo. The environment the build
# needs to find cargo is passed by reference ("PATH=$PATH", and RUSTUP_HOME/
# CARGO_HOME when set) for the pasting shell to expand; everything else is
# quoted with printf %q.
system_install_command() {
    local cmd='sudo env "PATH=$PATH"'
    [ -z "${RUSTUP_HOME:-}" ] || cmd+=' "RUSTUP_HOME=$RUSTUP_HOME"'
    [ -z "${CARGO_HOME:-}" ] || cmd+=' "CARGO_HOME=$CARGO_HOME"'
    cmd+=$(printf ' %q' "$script_path" --system "$1" --namespace "$2" --root "$3")
    printf '%s' "$cmd"
}

# Builds (as an unprivileged user, NEVER as root -- see build_native_command)
# and installs one native-command crate system-wide, root-owned: in the
# setuid tier if its own [package.metadata.native-command] table says
# setuid = true, else in the plain system tier (see mode_of). Requires
# running as root itself (for the final chown/chmod/placement only).
install_system() {
    local crate_path="$1" namespace="$2" root="$3"
    # sudo passes the caller's umask through; a restrictive one (e.g. 077)
    # would otherwise make every directory created below root-only (700),
    # hiding every command from everyone but root. 022 keeps whatever this
    # creates world-readable; the files themselves get explicit modes anyway
    # (install_root_copy).
    umask 022
    check_namespace "$namespace"
    [ -n "$root" ] || root="/etc/crush"
    [ "$(basename "$root")" != "modules" ] \
        || die "--root ($root) looks like a modules/ directory -- pass the directory that contains modules/ instead"
    # Checked first, before any build/mkdir work, so a doomed system
    # install fails immediately with a clear reason instead of a
    # confusing "permission denied" partway through.
    [ "$(id -u)" -eq 0 ] \
        || die "a system-wide install requires running this script as root, e.g.: $(system_install_command "$crate_path" "$namespace" "$root")"
    local manifest="$crate_path/Cargo.toml"
    [ -f "$manifest" ] || die "no Cargo.toml in $crate_path"
    local tier=system note=" (root-owned)"
    if [ "$(toml_get "$manifest" "package.metadata.native-command" "setuid")" = true ]; then
        tier=setuid note=" (setuid-root)"
    fi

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

    local module_dir build_output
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

    make_system_dirs "$module_dir"
    install_build_output "$build_output" "$module_dir" "$tier" "$namespace" "$note"
}

# --install / --system <crate-dir> --namespace <ns> [--root <dir>]: the
# direct, single-crate path to install (or re-install) just one
# native-command crate, rather than the full toolchain-check-and-build-
# everything flow below. --system is what that flow runs under sudo for each
# of crush's own native commands; --install is the per-user equivalent, for
# a user's own extra extensions or development.
#
# --build-only <crate-dir> is internal, not meant to be run directly: it's
# how install_system (above) gets a crate built as an unprivileged user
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
    --install|--system)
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
        if [ "$mode" = "--system" ]; then
            install_system "$crate_path" "$namespace" "$root"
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

[ "$(id -u)" -ne 0 ] || die "run this as yourself, not as root/sudo -- this script runs sudo itself for the system-wide step (to install one crate system-wide, use --system under sudo; see --help)"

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

# What the sudo'd --system step needs to find cargo again for its own
# de-escalated build (see install_system's matching comment).
sudo_env=("PATH=$PATH")
[ -z "${RUSTUP_HOME:-}" ] || sudo_env+=("RUSTUP_HOME=$RUSTUP_HOME")
[ -z "${CARGO_HOME:-}" ] || sudo_env+=("CARGO_HOME=$CARGO_HOME")

# Where the crush just installed looks for its system-wide modules: its
# build baked in $CRUSH_SYSCONFDIR (an empty value counting as unset,
# defaulting to /etc -- crush-lang/build.rs) plus /crush, so install there,
# not always /etc/crush.
system_root="${CRUSH_SYSCONFDIR:-/etc}/crush"

installed=0
while IFS= read -r member; do
    [ -n "$member" ] || continue
    member_dir="$repo_root/$member"
    manifest="$member_dir/Cargo.toml"
    [ -f "$manifest" ] || die "workspace member '$member' has no Cargo.toml at $manifest"
    has_toml_section "$manifest" "package.metadata.native-command" || continue

    namespace=$(toml_get "$manifest" "package.metadata.native-command" "namespace")
    [ -n "$namespace" ] || die "$manifest: package.metadata.native-command.namespace is missing"
    check_namespace "$namespace"
    setuid=$(toml_get "$manifest" "package.metadata.native-command" "setuid")
    # Every command this crate provides (see commands_of), for log lines,
    # e.g. "$dns.query $dns.query_reverse".
    commands=()
    while IFS= read -r command; do commands+=("$command"); done < <(commands_of "$member_dir")
    names=$(printf "\$$namespace.%s " "${commands[@]}")
    names="${names% }"

    # `os` (optional) restricts a command to one platform, e.g. "linux" for one that
    # reads the systemd journal; compared against `uname -s`, lowercased.
    os=$(toml_get "$manifest" "package.metadata.native-command" "os")
    if [ -n "$os" ] && [ "$os" != "$(uname -s | tr '[:upper:]' '[:lower:]')" ]; then
        info "skipping $names: only for $os"
        continue
    fi

    note=""
    [ "$setuid" != true ] || note=", setuid-root"
    info "installing $names system-wide into $system_root/modules/$namespace (root-owned$note) -- may prompt for your password via sudo..."
    sudo env "${sudo_env[@]}" "$script_path" --system "$member_dir" --namespace "$namespace" --root "$system_root" \
        || die "could not install $names system-wide (see the output above) -- nothing was installed into your home directory. Retry with: $(system_install_command "$member_dir" "$namespace" "$system_root")"
    installed=$((installed + ${#commands[@]}))

    # A per-user copy of any of these (e.g. from an earlier version of this
    # script, or a development --install) would permanently SHADOW the
    # system-wide copy just installed: crush's own module-merge rule makes a
    # per-user entry win over a system-wide one on a name collision
    # (crush-lang/src/modules.rs). Remove exactly this crate's files -- its
    # commands' .exec/.signature and its helper -- and the namespace
    # directory only if that leaves it empty; nothing else there is touched.
    user_dir="${XDG_CONFIG_HOME:-$HOME/.config}/crush/modules/$namespace"
    if [ -d "$user_dir" ]; then
        stale=()
        for command in "${commands[@]}"; do
            stale+=("$user_dir/$command.exec" "$user_dir/$command.signature")
        done
        helper=$(helper_name_of "$member_dir") || exit 1
        [ -z "$helper" ] || stale+=("$user_dir/$helper")
        for file in "${stale[@]}"; do
            if [ -e "$file" ] || [ -L "$file" ]; then
                rm -f "$file" || die "could not remove $file, a per-user copy that would shadow the system-wide install"
                info "removed per-user copy $file (it would shadow the system-wide install)"
            fi
        done
        if [ -z "$(ls -A "$user_dir")" ]; then
            rmdir "$user_dir" && info "removed empty per-user module directory $user_dir"
        fi
    fi
done < <(toml_get_array "$root_manifest" "workspace" "members")

info "done -- $installed native command(s) installed system-wide"
