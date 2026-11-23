#!/usr/bin/env bash
#
# Top-level, one-command install orchestrator for crush: checks/bootstraps a
# Rust toolchain, builds+installs crush itself (`cargo build --release &&
# cargo install --path .`, the project's own documented convention -- see
# README.md / CLAUDE.md), then discovers every native-command crate in this
# workspace and installs each one via scripts/install-native-command.sh.
#
# This script deliberately does NOT reimplement any of install-native-command.sh's
# own security-critical logic (ancestor-chain hardening, atomic/TOCTOU-safe
# installs, symlink awareness) -- it only discovers which crates need installing
# and with which flags, then calls that script to actually do the privileged
# file placement. See scripts/install-native-command.sh's own header comment
# for all of that.
#
# A native-command crate opts in by adding a [package.metadata.native-command]
# table to its own Cargo.toml, e.g.:
#
#   [package.metadata.native-command]
#   namespace = "host"
#   setuid = true
#
# `namespace` is required; `setuid` defaults to false if omitted. Every member
# listed in the workspace root Cargo.toml's [workspace] members that carries
# this table is installed; members without it are ordinary workspace crates
# (grpc-service, ssh-service, ...) and are silently skipped -- they are not
# native commands at all.
#
# Usage:
#   scripts/install.sh [--help]
#
# This script never escalates its own privileges (no internal `sudo`) and
# never attempts to bootstrap a Rust toolchain, or build/install crush itself,
# as root -- see the root-vs-non-root handling below and in the comments on
# determine_invoking_user().
set -euo pipefail

script_name=$(basename "$0")
script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd "$script_dir/.." && pwd)
root_manifest="$repo_root/Cargo.toml"
install_native_command_sh="$script_dir/install-native-command.sh"

usage() {
    cat <<EOF
Usage: $script_name [--help]

One-command install for crush:
  1. Check for a Rust toolchain meeting this project's own declared
     rust-version (root Cargo.toml), bootstrapping one via rustup if missing
     or too old.
  2. Build and install crush itself (cargo build --release && cargo install
     --path .).
  3. Discover every native-command crate in the workspace (any
     [workspace] member whose own Cargo.toml has a
     [package.metadata.native-command] table) and install each one via
     scripts/install-native-command.sh.

Run as a normal (non-root) user for a per-user install. Any native command
whose metadata declares setuid = true needs a second, privileged pass --
this script never escalates its own privileges (no internal sudo); when run
as a normal user it builds those crates but does not install them, and
prints the exact follow-up "sudo scripts/install-native-command.sh --binary
... --signature ... --setuid ..." command(s) to run instead.

Run the whole script again under sudo to perform that privileged pass
directly (every discovered native command, setuid or not, is then installed
by this script in one go) -- see scripts/install-native-command.sh --help
for the granular, manual equivalent of either step.
EOF
}

for arg in "$@"; do
    case "$arg" in
        -h|--help) usage; exit 0 ;;
        *) usage >&2; echo "$script_name: error: unrecognized argument: $arg" >&2; exit 1 ;;
    esac
done

die() {
    echo "$script_name: error: $*" >&2
    exit 1
}

info() {
    echo "$script_name: $*" >&2
}

# Extracts a key's value from one specific TOML table in a Cargo.toml file.
#   $1  manifest path
#   $2  dotted section name, no brackets, e.g. "package" or
#       "package.metadata.native-command"
#   $3  key name
# Prints the key's value (quotes stripped for a plain string; printed as-is,
# trailing whitespace/comment stripped, for a bareword like true/false) for
# the first match of that key within that exact section -- or nothing if the
# section or key isn't present. Matches the section header by exact string
# equality (not a regex) so a literal "." in a nested table name like
# "package.metadata.native-command" needs no escaping. Mirrors
# install-native-command.sh's own pkg_name-extraction awk pattern (restrict to
# one section, then match a key within it), generalized to an arbitrary
# section/key pair since this script needs several: package.rust-version,
# workspace.members (via toml_get_array below, since that one's a multi-line
# array, not a scalar), and each candidate member's own
# package.metadata.native-command.{namespace,setuid}.
toml_get() {
    local manifest="$1" section="$2" key="$3"
    awk -v section="[$section]" -v key="$key" '
        $0 == section { in_sec = 1; next }
        /^\[/ { in_sec = 0 }
        in_sec && $0 ~ "^[[:space:]]*" key "[[:space:]]*=" {
            line = $0
            sub("^[^=]*=[[:space:]]*", "", line)
            if (match(line, /^"[^"]*"/)) {
                print substr(line, 2, RLENGTH - 2)
            } else {
                sub(/[[:space:]]*(#.*)?[[:space:]]*$/, "", line)
                print line
            }
            exit
        }
    ' "$manifest"
}

# Like toml_get, but for a multi-line TOML array of strings, e.g. this
# project's own [workspace] members = [ "a", "b", ... ] (which really does
# span several lines in the real root Cargo.toml) -- toml_get's single-line
# "=" match can't walk past the opening "[" and collect what follows on later
# lines, so this scans every line from the "key = [" line onward (still
# scoped to the right section first) until it sees a "]", printing every
# quoted string it finds along the way, one per line.
toml_get_array() {
    local manifest="$1" section="$2" key="$3"
    awk -v section="[$section]" -v key="$key" '
        $0 == section { in_sec = 1; next }
        /^\[/ { in_sec = 0 }
        in_sec && !in_arr && $0 ~ "^[[:space:]]*" key "[[:space:]]*=" { in_arr = 1 }
        in_sec && in_arr {
            line = $0
            while (match(line, /"[^"]*"/)) {
                print substr(line, RSTART + 1, RLENGTH - 2)
                line = substr(line, RSTART + RLENGTH)
            }
            if (line ~ /\]/) { in_arr = 0 }
        }
    ' "$manifest"
}

# True (exit 0) if version $1 >= version $2, both plain "X.Y.Z" (or "X.Y",
# "X") dotted-numeric strings -- e.g. comparing `rustc --version`'s own
# version field against this project's declared rust-version, without
# shelling out to anything (`sort -V` is GNU-only; this needs to work on
# macOS's own BSD toolchain too, consistent with the rest of this project's
# shell scripts staying portable). Each component is forced base-10 (10#$x)
# so a leading zero is never misread as octal.
version_ge() {
    local a="$1" b="$2"
    local -a av bv
    IFS=. read -r -a av <<<"$a"
    IFS=. read -r -a bv <<<"$b"
    local i
    for i in 0 1 2; do
        local ac="${av[i]:-0}" bc="${bv[i]:-0}"
        if ((10#$ac > 10#$bc)); then return 0; fi
        if ((10#$ac < 10#$bc)); then return 1; fi
    done
    return 0
}

# This project's own declared minimum Rust version, read from root Cargo.toml
# rather than hardcoded here -- see this script's own header comment for why
# (don't let this script's notion of "new enough" silently drift from the
# project's own).
required_rust_version=$(toml_get "$root_manifest" "package" "rust-version")
[ -n "$required_rust_version" ] || die "could not read package.rust-version from $root_manifest"

# Determines who this script should treat as "the real, non-root invoking
# user" for the two steps that must never run as root (Rust toolchain
# bootstrap, building/installing crush itself) -- even when this script
# itself is currently running as root (e.g. invoked via sudo, so that its
# later, privileged native-command --setuid installs can proceed in the same
# run). Sets the globals running_as_root, invoking_user, invoking_home.
#
#   - Not root at all: invoking_user is just whoever is running this script
#     ($(id -un)), invoking_home is $HOME.
#   - Root, with $SUDO_USER set to a real, non-root account: that's almost
#     certainly who actually ran `sudo scripts/install.sh`, so treat THEM as
#     the invoking user -- installing a Rust toolchain or crush itself into
#     root's own home directory when the real intent was plainly "set this
#     up for me" would be a surprising, likely-unwanted side effect. Looks up
#     that account's home directory via the password database (through
#     shell tilde-expansion, which consults the same source as `getpwnam`
#     on every platform this project targets, rather than guessing
#     "/home/$SUDO_USER" or "/Users/$SUDO_USER"), after checking $SUDO_USER
#     itself only contains characters a real username can contain -- it
#     comes from the environment, and this value is about to be used in a
#     tilde-expansion, so it's worth confirming it can't be anything other
#     than a plain account name first.
#   - Root with no usable $SUDO_USER (ran as root directly, not through
#     sudo, or sudo didn't set it): there is no safe way to guess whose
#     toolchain/install this should be. invoking_user is left empty; callers
#     must check for that and skip the toolchain-bootstrap/crush-build steps
#     with a clear message rather than ever touching root's own home
#     directory for them.
determine_invoking_user() {
    local euid
    euid=$(id -u)
    if [ "$euid" -ne 0 ]; then
        running_as_root=false
        invoking_user=$(id -un)
        invoking_home="${HOME:?\$HOME must be set}"
        return 0
    fi

    running_as_root=true
    invoking_user=""
    invoking_home=""
    if [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != "root" ]; then
        case "$SUDO_USER" in
            *[!a-zA-Z0-9._-]*)
                info "warning: \$SUDO_USER ($SUDO_USER) contains characters a real username shouldn't -- ignoring it, treating this as root with no determinable invoking user"
                return 0
                ;;
        esac
        local home
        home=$(eval echo "~$SUDO_USER" 2>/dev/null) || home=""
        if [ -n "$home" ] && [ -d "$home" ] && [ "$home" != "~$SUDO_USER" ]; then
            invoking_user="$SUDO_USER"
            invoking_home="$home"
        else
            info "warning: could not resolve a home directory for \$SUDO_USER ($SUDO_USER) -- treating this as root with no determinable invoking user"
        fi
    fi
    return 0
}

# Runs a shell command line as invoking_user -- directly, if this script
# itself isn't running as root (invoking_user is just us already); via
# `sudo -H -u` otherwise. Always sources the invoking user's own cargo env
# file first, if present, so a cargo/rustup install done earlier in this
# same run (or in a prior one) is visible on PATH even though this is a
# fresh, non-interactive, non-login shell that never read any profile/rc
# file -- using ${CARGO_HOME:-$invoking_home/.cargo}/env rather than always
# "$invoking_home/.cargo/env" so a CARGO_HOME override already set in this
# script's own environment (e.g. for testing against a throwaway toolchain
# install) is respected rather than bypassed.
run_as_invoker() {
    local cmd="$1"
    local cargo_env="${CARGO_HOME:-$invoking_home/.cargo}/env"
    local full="if [ -f '$cargo_env' ]; then . '$cargo_env'; fi; $cmd"
    if [ "$running_as_root" = true ] && [ "$invoking_user" != "$(id -un)" ]; then
        sudo -H -u "$invoking_user" bash -c "$full"
    else
        bash -c "$full"
    fi
}

# Step 1: make sure cargo/rustc are on PATH (for invoking_user) and meet this
# project's own declared rust-version, bootstrapping a toolchain via the
# standard, official rustup installer if not. Never attempted at all if
# invoking_user couldn't be determined while running as root -- see
# determine_invoking_user's own comment for why guessing would be wrong
# there instead of just clearly refusing.
ensure_rust_toolchain() {
    if [ "$running_as_root" = true ] && [ -z "$invoking_user" ]; then
        info "skipping Rust toolchain check: running as root with no determinable non-root invoking user (\$SUDO_USER unset/root/unresolvable). Installing a toolchain here would have to go into root's own home directory, which is almost certainly not what's wanted -- install Rust as your normal user first (see README.md), then re-run this script as that user, or re-run it via sudo from a shell where \$SUDO_USER correctly names that user."
        return 1
    fi

    local have_cargo=true have_rustc=true rustc_version=""
    if ! run_as_invoker "command -v cargo >/dev/null 2>&1"; then
        have_cargo=false
    fi
    if ! run_as_invoker "command -v rustc >/dev/null 2>&1"; then
        have_rustc=false
    fi
    if [ "$have_cargo" = true ] && [ "$have_rustc" = true ]; then
        rustc_version=$(run_as_invoker "rustc --version" | awk '{print $2}')
    fi

    if [ "$have_cargo" = true ] && [ "$have_rustc" = true ] && [ -n "$rustc_version" ] && version_ge "$rustc_version" "$required_rust_version"; then
        info "found rustc $rustc_version for $invoking_user (>= required $required_rust_version) -- toolchain OK"
        return 0
    fi

    if [ "$have_cargo" = true ] && [ "$have_rustc" = true ]; then
        info "rustc $rustc_version for $invoking_user is older than this project's required rust-version ($required_rust_version) -- bootstrapping a newer toolchain via rustup"
    else
        info "no usable cargo/rustc found on PATH for $invoking_user -- bootstrapping a Rust toolchain via rustup"
    fi

    # The standard, official rustup installer, run non-interactively (-y) as
    # invoking_user -- never as root (determine_invoking_user already
    # refused above if invoking_user couldn't be safely determined while
    # running as root). --default-toolchain stable matches what a human
    # following README.md's own "curl ... | sh" instructions would get by
    # just accepting the installer's own default.
    run_as_invoker "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable" \
        || die "rustup bootstrap failed for $invoking_user -- see its own output above"

    rustc_version=$(run_as_invoker "command -v cargo >/dev/null 2>&1 && command -v rustc >/dev/null 2>&1 && rustc --version" | awk '{print $2}')
    [ -n "$rustc_version" ] || die "rustup bootstrap for $invoking_user appeared to succeed, but cargo/rustc still aren't on PATH afterward"
    version_ge "$rustc_version" "$required_rust_version" \
        || die "rustup installed rustc $rustc_version for $invoking_user, which is still older than this project's required rust-version ($required_rust_version) -- this project's default stable toolchain should always satisfy its own declared minimum; something is unexpected here"
    info "bootstrapped rustc $rustc_version for $invoking_user"
    return 0
}

# Step 2: build and install crush itself, exactly the documented convention
# (README.md / CLAUDE.md): `cargo build --release && cargo install --path .`
# -- always as invoking_user, never as root, for the same reason the
# toolchain step above never is: even when this whole script is running as
# root (for the --setuid native-command passes below), installing crush
# itself into root's own cargo-install-root would not be what was wanted.
build_and_install_crush() {
    if [ "$running_as_root" = true ] && [ -z "$invoking_user" ]; then
        info "skipping build/install of crush itself: running as root with no determinable non-root invoking user (see the toolchain-check message above for why). Build and install crush as your normal user first: cd $repo_root && cargo build --release && cargo install --path ."
        return 1
    fi

    info "building and installing crush itself as $invoking_user (cargo build --release && cargo install --path .)..."
    run_as_invoker "cd '$repo_root' && cargo build --release && cargo install --path ." \
        || die "cargo build --release / cargo install --path . failed for $invoking_user -- see its own output above"
    info "crush itself built and installed for $invoking_user"
    return 0
}

# Finds the package name (bin target's default name) declared in a crate's
# own [package] section -- same awk pattern install-native-command.sh itself
# uses to derive its own default --name.
pkg_name_of() {
    toml_get "$1" "package" "name"
}

# Default install name for a native-command crate: its own package name with
# a leading "native-" prefix stripped (native-procs -> procs) -- mirrors
# install-native-command.sh's own default --name derivation exactly, since
# this script needs to predict that same name whenever it has to refer to an
# already-built binary/signature pair without re-deriving it via --path (the
# non-root, setuid-skipped follow-up-command case below).
command_name_of() {
    local pkg="$1"
    case "$pkg" in
        native-*) printf '%s\n' "${pkg#native-}" ;;
        *) printf '%s\n' "$pkg" ;;
    esac
}

# Runs `cargo build --release --manifest-path <manifest>` as invoking_user
# and prints the path to the resulting "bin" executable on stdout. Used only
# for the non-root, setuid-marked native-command case below: there, this
# script needs to hand a non-root-built binary's exact path to a *separate*,
# later `sudo ... --binary ... --setuid` invocation, so the privileged pass
# never has to run `cargo build` itself (see install-native-command.sh's own
# header comment on --binary for why that matters: cargo is frequently
# missing from sudo's restricted secure_path, and a build run as root leaves
# root-owned files under target/ that break later ordinary builds). This
# deliberately asks cargo itself where it put the binary, the same way
# install-native-command.sh's own build step does and for the same reason
# (a guessed target/release/<pkg> path would be wrong for a non-default
# CARGO_BUILD_TARGET_DIR/build.target-dir, and would silently install a
# stale binary if one happened to already sit at the guessed path) -- not a
# duplication of any of that script's security-critical ancestor-hardening
# logic, just the same ordinary "where did cargo just put this" lookup.
cargo_build_release_bin_path() {
    local manifest="$1" pkg="$2"
    local json_file
    json_file=$(mktemp "${TMPDIR:-/tmp}/install.sh.XXXXXX")
    local cargo_env="${CARGO_HOME:-$invoking_home/.cargo}/env"
    local cmd="if [ -f '$cargo_env' ]; then . '$cargo_env'; fi; cd '$repo_root' && cargo build --release --manifest-path '$manifest' --message-format=json-render-diagnostics"
    # Only ever called from the non-root branch below (setuid-marked native
    # command, not root) -- invoking_user is always just us there, so this
    # never needs sudo -- unlike run_as_invoker, which does double as both.
    bash -c "$cmd" >"$json_file" \
        || { rm -f "$json_file"; die "cargo build --release --manifest-path $manifest failed for $invoking_user -- see its own output above"; }

    local bin_lines bin_count bin_path
    bin_lines=$(grep '"reason":"compiler-artifact"' "$json_file" | grep '"kind":\[[^]]*"bin"[^]]*\]' || true)
    rm -f "$json_file"
    bin_count=0
    if [ -n "$bin_lines" ]; then
        bin_count=$(printf '%s\n' "$bin_lines" | grep -c '"executable":"[^"]')
    fi
    [ "$bin_count" -eq 1 ] || die "cargo build's own JSON output reported $bin_count built \"bin\" target executables for $pkg (expected exactly 1)"
    bin_path=$(printf '%s\n' "$bin_lines" | grep -o '"executable":"[^"]*"' | sed -E 's/^"executable":"//; s/"$//')
    [ -n "$bin_path" ] || die "could not extract the built executable path from cargo's own JSON output for $pkg"
    printf '%s\n' "$bin_path"
}

# Step 3: discover every native-command crate -- any [workspace] member
# whose own Cargo.toml has a [package.metadata.native-command] table --
# printing one "<member-dir>|<namespace>|<setuid>" line per crate found.
# Members with no such table (grpc-service, ssh-service, dns-service, ...)
# are not native commands at all and are silently skipped: this is exactly
# the convention this script introduces (see this script's own header
# comment), not a thing those crates are expected to opt out of individually.
discover_native_commands() {
    local member member_dir manifest namespace setuid
    while IFS= read -r member; do
        [ -n "$member" ] || continue
        member_dir="$repo_root/$member"
        manifest="$member_dir/Cargo.toml"
        [ -f "$manifest" ] || die "workspace member '$member' (from $root_manifest) has no Cargo.toml at $manifest"
        namespace=$(toml_get "$manifest" "package.metadata.native-command" "namespace")
        [ -n "$namespace" ] || continue
        setuid=$(toml_get "$manifest" "package.metadata.native-command" "setuid")
        case "$setuid" in
            true) setuid=true ;;
            false|"") setuid=false ;;
            *) die "$manifest: package.metadata.native-command.setuid is '$setuid', expected the bareword true or false" ;;
        esac
        printf '%s|%s|%s\n' "$member_dir" "$namespace" "$setuid"
    done < <(toml_get_array "$root_manifest" "workspace" "members")
}

# --- main ---------------------------------------------------------------
#
# Wrapped in a function (rather than running at top level) so this script
# can also be `source`d with INSTALL_SH_NO_MAIN=1 set, for shell-level unit
# tests of the helper functions above (toml_get, toml_get_array, version_ge,
# command_name_of, determine_invoking_user, ...) without triggering a real
# install.
main() {

determine_invoking_user

if [ "$running_as_root" = true ]; then
    if [ -n "$invoking_user" ]; then
        info "running as root, invoked via sudo by $invoking_user -- will build/install crush itself as $invoking_user, then install every discovered native command (setuid or not) directly."
    else
        info "running as root with no determinable invoking user -- steps 1-2 (toolchain + crush build/install) will be skipped (see messages below); only native-command installs will run, all directly, since root privilege is already held."
    fi
else
    info "running as $invoking_user (not root) -- will perform the toolchain check, build/install crush, and install every non-setuid native command directly. Any native command needing --setuid will be built but not installed; a follow-up privileged command will be printed at the end."
fi

toolchain_ok=true
ensure_rust_toolchain || toolchain_ok=false

if [ "$toolchain_ok" = true ]; then
    build_and_install_crush || true
else
    info "skipping crush build/install: no usable Rust toolchain for $invoking_user"
fi

# Deliberately NOT collected into a bash array first (e.g. via `mapfile`,
# itself unavailable here anyway): macOS's shipped /usr/bin/env bash is still
# 3.2 (no mapfile, and -- same reason install-native-command.sh's own
# current_tmp is a plain scalar, not an array -- `set -u` there treats
# expanding a zero-element array as an unbound-variable error). A workspace
# with no native-command crates at all would make that array empty, so this
# processes discover_native_commands' output directly in a single
# `while read` loop instead (a plain process substitution, not a pipe, so
# the loop body runs in this shell and the counters/accumulator file below
# survive past it) -- and follow-up messages are collected into a plain temp
# file for the same reason, rather than into an array.
followups_file=$(mktemp "${TMPDIR:-/tmp}/install.sh.followups.XXXXXX")
trap 'rm -f "$followups_file"' EXIT
discovered_count=0
installed_count=0
failed_count=0

# Captured via command substitution, NOT `done < <(discover_native_commands)`
# (process substitution): discover_native_commands can itself `die` (e.g. a
# workspace member with malformed package.metadata.native-command.setuid) --
# under process substitution, that producer runs in its own subshell, so its
# `exit 1` would only kill that subshell while the `while read` loop here
# just saw a (truncated) end-of-input and the main script carried on to
# report success regardless. Explicitly checking this command substitution's
# own exit status catches that for real, instead of silently continuing past
# a discovery failure.
native_commands_list=$(discover_native_commands) || die "discovering native-command crates failed -- see error above"

while IFS= read -r entry; do
    [ -n "$entry" ] || continue
    discovered_count=$((discovered_count + 1))
    member_dir="${entry%%|*}"
    rest="${entry#*|}"
    namespace="${rest%%|*}"
    setuid="${rest#*|}"
    pkg=$(pkg_name_of "$member_dir/Cargo.toml")
    name=$(command_name_of "$pkg")

    if [ "$running_as_root" = true ]; then
        info "installing \$$namespace.$name from $member_dir (setuid=$setuid) directly, as root..."
        args=(--path "$member_dir" --namespace "$namespace")
        [ "$setuid" = true ] && args+=(--setuid)
        if "$install_native_command_sh" "${args[@]}"; then
            installed_count=$((installed_count + 1))
        else
            failed_count=$((failed_count + 1))
            info "FAILED installing \$$namespace.$name -- see error above"
        fi
        continue
    fi

    if [ "$setuid" != true ]; then
        info "installing \$$namespace.$name from $member_dir as $invoking_user..."
        if "$install_native_command_sh" --path "$member_dir" --namespace "$namespace"; then
            installed_count=$((installed_count + 1))
        else
            failed_count=$((failed_count + 1))
            info "FAILED installing \$$namespace.$name -- see error above"
        fi
        continue
    fi

    # setuid=true and we're not root: build it now (as invoking_user, no
    # privilege needed for a plain build) so the privileged follow-up step
    # is a pure copy+chown with no compilation at all, then report the exact
    # command to run under sudo.
    if [ "$toolchain_ok" != true ]; then
        info "skipping build of \$$namespace.$name (needs --setuid): no usable Rust toolchain for $invoking_user"
        printf '%s\n' "# could not pre-build \$$namespace.$name -- no usable Rust toolchain; install one, then: sudo $install_native_command_sh --path '$member_dir' --namespace '$namespace' --setuid" >>"$followups_file"
        continue
    fi
    info "\$$namespace.$name declares setuid = true -- building it now as $invoking_user so the privileged install below needs no build step..."
    bin_path=$(cargo_build_release_bin_path "$member_dir/Cargo.toml" "$pkg")
    signature_path="$member_dir/$name.signature"
    [ -f "$signature_path" ] || die "expected signature file $signature_path for \$$namespace.$name not found"
    printf '%s\n' "sudo $install_native_command_sh --binary '$bin_path' --signature '$signature_path' --namespace '$namespace' --name '$name' --setuid" >>"$followups_file"
done <<<"$native_commands_list"

if [ "$discovered_count" -eq 0 ]; then
    info "no native-command crates found in the workspace (no member has a [package.metadata.native-command] table)"
fi

echo >&2
info "=== summary ==="
if [ "$toolchain_ok" = true ]; then
    info "Rust toolchain: OK for $invoking_user"
else
    info "Rust toolchain: NOT checked/bootstrapped (see message above)"
fi
info "native commands installed directly this run: $installed_count"
if [ "$failed_count" -gt 0 ]; then
    info "native commands that FAILED to install this run: $failed_count"
fi
if [ -s "$followups_file" ]; then
    info "native commands needing a separate, privileged (--setuid) install pass:"
    while IFS= read -r cmd; do
        info "  $cmd"
    done <"$followups_file"
    info "Run the command(s) above (already built -- no rebuild needed) to finish installing them, or re-run this whole script under sudo to do every native-command install, setuid or not, in one privileged pass."
fi
rm -f "$followups_file"

if [ "$failed_count" -gt 0 ]; then
    return 1
fi
return 0
}

if [ "${INSTALL_SH_NO_MAIN:-}" != "1" ]; then
    main "$@"
    exit $?
fi
