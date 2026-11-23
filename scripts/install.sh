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
# This script never escalates its own privileges: the only internal `sudo`
# use (run_as_invoker, below) drops FROM root down TO the invoking user, when
# this script itself is run as root via sudo -- never the reverse. It never
# attempts to bootstrap a Rust toolchain, or build/install crush itself (or,
# as of the fix for the false-success setuid bug below, build any
# native-command crate), as root -- see the root-vs-non-root handling below
# and in the comments on determine_invoking_user().
set -euo pipefail

script_name=$(basename "$0")
script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd "$script_dir/.." && pwd)
root_manifest="$repo_root/Cargo.toml"
install_native_command_sh="$script_dir/install-native-command.sh"

# The sysconfdir crush itself would resolve to at runtime -- i.e. exactly
# what sys_conf_dir() resolves to in crush-lang/src/interactive/mod.rs
# (sys_conf_dir() just wraps env!("CRUSH_SYSCONFDIR"), baked in by
# crush-lang/build.rs at COMPILE time from the CRUSH_SYSCONFDIR env var that
# was present in cargo's own environment during that build, defaulting to
# "/etc" if unset). This is genuinely the SAME value a build this script
# itself performs (step 2 below) will bake in -- in BOTH root and non-root
# mode. In non-root mode that was always true (build_and_install_crush runs
# in this same process's own environment, no privilege boundary crossed). In
# root mode it requires one more thing: run_as_invoker's `sudo -H -u` drop
# explicitly re-exports CRUSH_SYSCONFDIR into the invoking user's build
# environment below -- `sudo` resets the environment by default (Debian/
# Ubuntu's own default /etc/sudoers), which previously meant a root-mode
# `CRUSH_SYSCONFDIR=/opt/etc sudo bash scripts/install.sh` built a crush
# binary with the DEFAULT "/etc" baked in while this script itself installed
# into /opt/etc/crush -- a silent, narrower instance of the same false-
# success class as the setuid-shadowing bug below (reproduced and fixed; see
# docs/superpowers/plans/top-level-install-script-report.md). Without that
# explicit re-export, this comment's claim would be false exactly in that
# case -- see run_as_invoker's own comment for the fix itself.
system_sysconfdir="${CRUSH_SYSCONFDIR:-/etc}"

# Every setuid install this script performs or recommends points here,
# explicitly, via --root -- never at an ambient $XDG_CONFIG_HOME/$HOME, which
# a setuid install must never rely on (see the header comment on
# install-native-command.sh's own --root flag, and this script's own
# docs/superpowers/plans/top-level-install-script-report.md for exactly why:
# $HOME is not a safe location for a setuid binary, and under sudo on
# Debian/Ubuntu it resolves to root's own home, not the real invoking user's --
# a dead setuid bit that silently reports success).
system_module_root="$system_sysconfdir/crush"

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

Run as a normal (non-root) user for a per-user install. Every native command
is installed per-user, including one whose metadata declares setuid = true
(installed WITHOUT the setuid bit, so it works immediately, exactly like a
plain non-setuid native command) -- this script never escalates its own
privileges (no internal sudo escalation), so it can never set the setuid bit
itself. For any such command, it also prints the exact, optional follow-up
"sudo scripts/install-native-command.sh --binary ... --signature ... --root
$system_module_root --setuid ..." command that upgrades that one command to
a system-wide, setuid-root install afterward (e.g. so \$host.procs can see
every user's processes, not just the invoking user's own) -- run it only if
you actually want that.

Run the whole script again under sudo to perform that privileged pass
directly for every discovered native command, setuid or not, installing all
of them system-wide under $system_module_root in one go (building each one
first as the invoking user -- \$SUDO_USER -- never as root, since cargo is
frequently missing from sudo's own restricted secure_path, and a build run
as root leaves root-owned files under this checkout's own target/) -- see
scripts/install-native-command.sh --help for the granular, manual equivalent
of either step.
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
#
# Each component is also stripped down to its own leading digits before that
# arithmetic comparison, so a prerelease-suffixed component like rustc's own
# "1.95.0-nightly" (the "0-nightly" component) doesn't reach `((...))` as-is:
# bash arithmetic parses "-nightly" as subtracting the *variable* $nightly,
# which is unset, and `set -u` makes referencing it in an arithmetic context
# a hard "unbound variable" error -- reproduced directly with
# `version_ge 1.95.0-nightly 1.95.0` before this fix. A component that's
# nothing but a non-digit suffix (should never happen for a real version)
# falls back to 0 rather than failing the same way.
version_ge() {
    local a="$1" b="$2"
    local -a av bv
    IFS=. read -r -a av <<<"$a"
    IFS=. read -r -a bv <<<"$b"
    local i
    for i in 0 1 2; do
        local ac="${av[i]:-0}" bc="${bv[i]:-0}"
        ac="${ac%%[^0-9]*}"; ac="${ac:-0}"
        bc="${bc%%[^0-9]*}"; bc="${bc:-0}"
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
#     than a plain account name first -- AND that `id -u --` recognizes it as
#     an existing account, before ever doing that tilde-expansion: the
#     literal string "-" passes the character-class check on its own (it's a
#     legal character in a real username), but `eval echo ~-` is bash's own
#     "previous working directory" syntax, not a tilde-expansion of a
#     username at all -- it would silently resolve to $OLDPWD instead of a
#     real user's home directory. Confirming the account actually exists
#     first catches that (no real system has an account literally named "-")
#     without having to abandon tilde-expansion for the actual home-directory
#     lookup itself.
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
        if ! id -u -- "$SUDO_USER" >/dev/null 2>&1; then
            info "warning: \$SUDO_USER ($SUDO_USER) does not name an existing user account -- ignoring it, treating this as root with no determinable invoking user"
            return 0
        fi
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
#
# The `sudo -H -u` branch also explicitly re-exports CRUSH_SYSCONFDIR (via
# `env`) into the command it runs -- `sudo`'s default `env_reset` (Debian/
# Ubuntu's own default /etc/sudoers, among others) strips everything not on
# its own `env_keep` allowlist, which CRUSH_SYSCONFDIR is never on. Without
# this, `build_and_install_crush`'s `cargo build --release` below -- which is
# exactly what bakes CRUSH_SYSCONFDIR into the built crush binary via
# crush-lang/build.rs -- would silently build against the compiled-in
# DEFAULT ("/etc") even when this script's own root-mode environment, and
# therefore $system_module_root above, was told to use something else: a
# narrower instance of the exact false-success class the setuid-shadowing fix
# elsewhere in this script exists to prevent (reproduced directly: before
# this, `sudo CRUSH_SYSCONFDIR=/opt/etc bash scripts/install.sh` installed
# into /opt/etc/crush and reported success, while the crush binary it had
# just built only ever looked in /etc). Harmless to pass unconditionally to
# every run_as_invoker call (the toolchain-check/rustup-bootstrap commands
# that also go through this function simply never look at it).
run_as_invoker() {
    local cmd="$1"
    local cargo_env="${CARGO_HOME:-$invoking_home/.cargo}/env"
    local full="if [ -f '$cargo_env' ]; then . '$cargo_env'; fi; $cmd"
    if [ "$running_as_root" = true ] && [ "$invoking_user" != "$(id -un)" ]; then
        sudo -H -u "$invoking_user" env CRUSH_SYSCONFDIR="$system_sysconfdir" bash -c "$full"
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
    #
    # `set -o pipefail;` is prepended to the command string itself (run_as_
    # invoker hands it to a fresh, separate `bash -c`/`sudo ... bash -c`,
    # which does NOT inherit this script's own top-level `set -o pipefail`)
    # so a real `curl` failure (network error, bad cert, etc.) surfaces as a
    # nonzero exit from this whole pipeline -- without it, `sh`'s own exit
    # status is what this `||` sees, and `sh -s --` given empty stdin (what
    # a failed curl leaves it) exits 0, masking the real failure behind a
    # misleading "appeared to succeed" message instead of a clear "bootstrap
    # failed" one.
    run_as_invoker "set -o pipefail; curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable" \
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

# Runs `cargo build --release --manifest-path <manifest>` as invoking_user --
# via `sudo -H -u` to drop from root, exactly like run_as_invoker, whenever
# this script itself is currently running as root (the root-mode native-
# command dispatch below, as of the fix for root building native commands
# itself: an earlier version of this script let install-native-command.sh's
# own --path mode run `cargo build` directly as root in that case, which (a)
# fails outright on a rustup-installed toolchain, since cargo lives under
# $HOME/.cargo/bin, which is not on sudo's own restricted secure_path -- or
# any locked-down PATH a root shell happens to have -- and (b) even where it
# does work, leaves root-owned files under this checkout's own target/,
# breaking the invoking user's later, ordinary non-root builds in the same
# checkout) -- or directly otherwise (not running as root at all, so
# invoking_user is always just us). Prints the path to the resulting "bin"
# executable on stdout, so the caller can hand a non-root-built binary's
# exact path to a *separate*, later `install-native-command.sh --binary ...`
# invocation (run as root only for the actual privileged file-placement
# step, with no build step of its own at all -- see that script's own header
# comment on --binary for why that matters, same reasoning as above). This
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
    local build_rc=0
    if [ "$running_as_root" = true ] && [ "$invoking_user" != "$(id -un)" ]; then
        sudo -H -u "$invoking_user" bash -c "$cmd" >"$json_file" || build_rc=$?
    else
        bash -c "$cmd" >"$json_file" || build_rc=$?
    fi
    if [ "$build_rc" -ne 0 ]; then
        rm -f "$json_file"
        die "cargo build --release --manifest-path $manifest failed for $invoking_user -- see its own output above"
    fi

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

# True (exit 0) if $1 is safe to use as a path component derived directly
# from crate-supplied metadata (a namespace or name) -- letters, digits, '-'
# and '_' only, non-empty. Deliberately conservative (no '.' at all, so
# nothing resembling ".." or a leading "." is even expressible) rather than
# trying to enumerate every specific unsafe pattern: this value flows
# straight into a filesystem path (--namespace/--name, below, which
# install-native-command.sh joins onto --root with no further validation of
# its own -- that script trusts its caller here), so a crate that set
# namespace = "../escaped" must be refused outright rather than silently
# installing somewhere outside modules/ entirely (reproduced directly before
# this fix: it does exactly that).
is_safe_identifier() {
    case "$1" in
        '') return 1 ;;
        *[!a-zA-Z0-9_-]*) return 1 ;;
        *) return 0 ;;
    esac
}

# True (exit 0) if $2 is itself a safe path component (see is_safe_identifier
# above) -- used to validate both namespace and name (whether name is an
# explicit --name override or just the plain package-name-derived default)
# right before either is used to build any filesystem path, with a clear,
# specific `die` (naming the manifest, the field, and the value) rather than
# a generic failure if it isn't.
require_safe_identifier() {
    local manifest="$1" field="$2" value="$3"
    is_safe_identifier "$value" \
        || die "$manifest: package.metadata.native-command.$field ('$value') is not a safe identifier -- only letters, digits, '-' and '_' are allowed (no '/', no '..', no '.' at all), since this value is used directly to build a filesystem path under $system_module_root or a per-user config directory"
}

# True (exit 0) if $2 (a dotted TOML section name, no brackets, same
# convention as toml_get/toml_get_array above) appears as an exact section
# header anywhere in $1 -- used by discover_native_commands below to tell
# "this crate has no [package.metadata.native-command] table at all" (a
# workspace member that just isn't a native command, e.g. grpc-service --
# correctly, silently skipped) apart from "this crate HAS that table, but a
# required field inside it is missing/empty/invalid" (a real
# misconfiguration that must be a loud, clear failure, not indistinguishable
# from the first case -- toml_get alone can't tell these apart, since it
# prints nothing for a key that's merely missing from an otherwise-present
# section too).
has_toml_section() {
    local manifest="$1" section="$2"
    awk -v section="[$section]" '
        $0 == section { found = 1; exit }
        END { exit !found }
    ' "$manifest"
}

# True (exit 0) if a --setuid install at $system_module_root could plausibly
# work on THIS platform -- a cheap, early, informational check only. It
# looks for a symlinked ancestor directory above $system_module_root (e.g.
# macOS's own /etc, a symlink to /private/etc) the same way install-native-
# command.sh's own --setuid ancestor-safety check would, so this script can
# print a clear, upfront refusal (and, where sensible, fall back to a non-
# setuid install instead) BEFORE doing a possibly slow release build, rather
# than letting that already-hardened script fail partway through with a
# less contextualized message. Deliberately NOT a reimplementation of that
# script's own full ownership/hardening logic (see this script's header
# comment on why) -- just the one fact that's permanent for a given platform
# and worth knowing before doing any work at all. A real --setuid install
# attempt still goes through install-native-command.sh's own full check
# regardless (this is a preflight convenience, not a replacement for it).
system_setuid_root_usable() {
    local check_dir
    check_dir=$(dirname "$system_module_root")
    while :; do
        [ -L "$check_dir" ] && return 1
        [ "$check_dir" = "/" ] && break
        check_dir=$(dirname "$check_dir")
    done
    return 0
}

# Prints the per-user crush config directory (the one directly containing
# modules/) for invoking_user -- mirrors install-native-command.sh's own
# default --root resolution exactly ($XDG_CONFIG_HOME/crush if set, else
# $HOME/.config/crush), evaluated as invoking_user would see it: directly,
# when this script isn't running as root (invoking_user is just us already,
# so this script's own $HOME/$XDG_CONFIG_HOME already ARE invoking_user's);
# via the same sudo -H -u drop run_as_invoker uses otherwise, so a root-mode
# run resolves the REAL invoking user's own per-user config directory
# (correct $HOME via sudo -H), never root's own.
#
# This exists to find (and, below, remove) a pre-existing per-user, non-
# setuid copy of a native command that a PRIOR non-root run of this script
# may have installed there (see the per-user install in the non-root,
# setuid=true branch below) -- crush's own module-merge rule
# (crush-lang/src/modules.rs: a per-user entry wins over a system-wide one on
# a name collision) makes that per-user copy permanently SHADOW a correct,
# later system-wide install at the exact same namespace/name, unless it's
# removed once the system-wide copy actually lands. Reproduced directly: a
# user installs non-root (getting a working, non-setuid per-user copy), then
# either runs the printed privileged follow-up command or a full root-mode
# `sudo scripts/install.sh` run -- both previously reported "installed and
# verified setuid-root", exit 0, while that same user's own crush never saw
# it at all, because their earlier per-user copy won the merge.
user_module_root() {
    run_as_invoker 'printf "%s\n" "${XDG_CONFIG_HOME:-$HOME/.config/crush}"'
}

# Removes a pre-existing per-user copy of $namespace.$name (both the .exec
# and .signature halves, under user_module_root's own modules/ subtree) for
# invoking_user, if one exists -- called only AFTER a system-wide install of
# that same command has already succeeded (never before: if the system-wide
# install itself fails, the user's own working per-user copy is left alone
# rather than removing their only working copy for nothing). See
# user_module_root's own comment for exactly why this is necessary at all.
#
# Sets the global shadow_warning_count (never decrements it) if removal
# itself fails -- main() treats that as a reason to exit nonzero despite the
# install having otherwise succeeded, since a stale per-user copy that
# couldn't be removed would leave $namespace.$name's real, effective
# behavior silently unchanged from before this run (a false success of
# exactly the same shape this function exists to prevent, just at one more
# remove: now an unremovable leftover rather than nothing ever checking at
# all).
remove_shadowing_user_copy() {
    local namespace="$1" name="$2"
    local user_root user_exec user_signature
    user_root=$(user_module_root)
    [ -n "$user_root" ] || return 0
    user_exec="$user_root/modules/$namespace/$name.exec"
    user_signature="$user_root/modules/$namespace/$name.signature"
    if [ -e "$user_exec" ] || [ -e "$user_signature" ]; then
        info "removing pre-existing per-user copy of \$$namespace.$name at $user_exec (and its .signature) for $invoking_user -- crush's own module-merge rule makes a per-user entry win over a system-wide one on a name collision, so leaving it in place would make the system-wide install just completed above invisible to $invoking_user despite reporting success."
        if rm -f "$user_exec" "$user_signature"; then
            info "removed the stale per-user copy for $invoking_user -- the system-wide install above is now the only one, and is correctly visible."
        else
            shadow_warning_count=$((shadow_warning_count + 1))
            info "WARNING: could not remove $user_exec / $user_signature -- \$$namespace.$name may still be SHADOWED by this stale per-user copy for $invoking_user, despite the system-wide install above reporting success. Remove it manually: rm -f '$user_exec' '$user_signature'"
        fi
    fi
}

# Step 3: discover every native-command crate -- any [workspace] member
# whose own Cargo.toml has a [package.metadata.native-command] table --
# printing one "<member-dir>|<namespace>|<setuid>" line per crate found.
# Members with no such table (grpc-service, ssh-service, dns-service, ...)
# are not native commands at all and are silently skipped: this is exactly
# the convention this script introduces (see this script's own header
# comment), not a thing those crates are expected to opt out of individually.
#
# A member that DOES have the table, but whose `namespace` is missing,
# empty, or not a safe identifier (see is_safe_identifier above), is a real
# misconfiguration, not a "not a native command" case -- this `die`s with a
# clear, specific message instead of silently `continue`-ing past it (an
# earlier version of this script did exactly that: a crate with the table
# present but `namespace` misspelled/empty was indistinguishable from one
# with no table at all, and the whole script still reported overall success).
discover_native_commands() {
    local member member_dir manifest namespace setuid
    while IFS= read -r member; do
        [ -n "$member" ] || continue
        member_dir="$repo_root/$member"
        manifest="$member_dir/Cargo.toml"
        [ -f "$manifest" ] || die "workspace member '$member' (from $root_manifest) has no Cargo.toml at $manifest"
        has_toml_section "$manifest" "package.metadata.native-command" || continue
        namespace=$(toml_get "$manifest" "package.metadata.native-command" "namespace")
        [ -n "$namespace" ] || die "$manifest: [package.metadata.native-command] table is present but 'namespace' is missing or empty -- namespace is required for a native-command crate"
        require_safe_identifier "$manifest" "namespace" "$namespace"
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
        info "running as root, invoked via sudo by $invoking_user -- will build/install crush itself as $invoking_user, then build each discovered native command as $invoking_user and install every one of them (setuid or not) system-wide under $system_module_root."
    else
        info "running as root with no determinable invoking user (\$SUDO_USER unset/root/unresolvable) -- steps 1-2 (toolchain + crush build/install) AND step 3 (native-command installs) will all be skipped (see messages below): every one of them needs to build as a real, non-root user, and there's no safe way to guess who that should be here. Re-run this script as your normal user first (non-root run), then re-run it via sudo from a shell where \$SUDO_USER correctly names that user to finish any --setuid upgrade."
    fi
else
    info "running as $invoking_user (not root) -- will perform the toolchain check, build/install crush, and install every native command directly and per-user, including one that declares setuid = true (installed WITHOUT the setuid bit, so it works immediately). For any such command, an optional follow-up privileged command (installing it system-wide, WITH the setuid bit, under $system_module_root) will also be printed at the end."
fi

toolchain_ok=true
ensure_rust_toolchain || toolchain_ok=false

if [ "$toolchain_ok" = true ]; then
    build_and_install_crush || true
else
    if [ "$running_as_root" = true ]; then
        info "skipping crush build/install: running as root with no determinable invoking user (see the toolchain-check message above)"
    else
        info "skipping crush build/install: no usable Rust toolchain for $invoking_user"
    fi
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
shadow_warning_count=0

# Captured via command substitution, NOT `done < <(discover_native_commands)`
# (process substitution): discover_native_commands can itself `die` (e.g. a
# workspace member with malformed package.metadata.native-command.setuid, or
# -- as of the Fix 4 validation above -- a missing/invalid namespace, or one
# that isn't a safe path component) -- under process substitution, that
# producer runs in its own subshell, so its `exit 1` would only kill that
# subshell while the `while read` loop here just saw a (truncated) end-of-
# input and the main script carried on to report success regardless.
# Explicitly checking this command substitution's own exit status catches
# that for real, instead of silently continuing past a discovery failure.
# Run unconditionally (even in the root-with-no-invoking-user case below, via
# the skip flag) so a metadata misconfiguration is still caught and reported
# loudly, rather than only discovered on a later, successful run.
native_commands_list=$(discover_native_commands) || die "discovering native-command crates failed -- see error above"

# Root mode with no determinable invoking user can't safely build ANY
# native-command crate (see the message already printed above, right after
# determine_invoking_user) -- there is no user to build as, and building as
# root itself is exactly the thing Fix 2 removed. Discovery above still ran
# (so a metadata error is still caught loudly), but no crate is actually
# built or installed in this case.
skip_native_command_installs=false
if [ "$running_as_root" = true ] && [ -z "$invoking_user" ]; then
    skip_native_command_installs=true
fi

if [ "$skip_native_command_installs" != true ]; then
while IFS= read -r entry; do
    [ -n "$entry" ] || continue
    discovered_count=$((discovered_count + 1))
    member_dir="${entry%%|*}"
    rest="${entry#*|}"
    namespace="${rest%%|*}"
    setuid="${rest#*|}"
    pkg=$(pkg_name_of "$member_dir/Cargo.toml")
    name=$(command_name_of "$pkg")
    require_safe_identifier "$member_dir/Cargo.toml" "name" "$name"
    manifest="$member_dir/Cargo.toml"

    if [ "$running_as_root" = true ]; then
        # Build as invoking_user (never as root -- see
        # cargo_build_release_bin_path's own doc comment for exactly why),
        # then install the already-built binary system-wide under
        # $system_module_root, explicitly -- never relying on an ambient
        # $XDG_CONFIG_HOME/$HOME under sudo, which is exactly the false-
        # success setuid bug this script used to have (see this script's
        # own header comment on system_module_root).
        info "building \$$namespace.$name from $member_dir as $invoking_user..."
        bin_path=$(cargo_build_release_bin_path "$manifest" "$pkg")
        signature_path="$member_dir/$name.signature"
        [ -f "$signature_path" ] || die "expected signature file $signature_path for \$$namespace.$name not found"

        effective_setuid="$setuid"
        if [ "$setuid" = true ] && ! system_setuid_root_usable; then
            info "warning: \$$namespace.$name declares setuid = true, but a --setuid install under $system_module_root can never work on this platform (an ancestor directory above it is a symlink -- e.g. macOS's own /etc, a symlink to /private/etc; install-native-command.sh's own --setuid ancestor check would always refuse it). Installing it WITHOUT the setuid bit instead, system-wide, so \$$namespace.$name still works (just not across users)."
            effective_setuid=false
        fi

        info "installing \$$namespace.$name -> $system_module_root (setuid=$effective_setuid), as root..."
        args=(--binary "$bin_path" --signature "$signature_path" --namespace "$namespace" --name "$name" --root "$system_module_root")
        [ "$effective_setuid" = true ] && args+=(--setuid)
        if "$install_native_command_sh" "${args[@]}"; then
            installed_count=$((installed_count + 1))
            # The system-wide install above just succeeded -- now check for
            # (and remove) a pre-existing per-user copy at the same
            # namespace/name for the real invoking user, which would
            # otherwise permanently SHADOW this system-wide install via
            # crush's own module-merge precedence. See
            # remove_shadowing_user_copy's own comment for why this runs
            # only AFTER a confirmed success, and for every discovered
            # command here, not just a setuid one -- the same shadowing
            # problem applies to any system-wide install colliding with an
            # earlier per-user one, regardless of setuid.
            remove_shadowing_user_copy "$namespace" "$name"
        else
            failed_count=$((failed_count + 1))
            info "FAILED installing \$$namespace.$name -- see error above"
        fi
        continue
    fi

    if [ "$setuid" != true ]; then
        info "installing \$$namespace.$name from $member_dir as $invoking_user..."
        if "$install_native_command_sh" --path "$member_dir" --namespace "$namespace" --name "$name"; then
            installed_count=$((installed_count + 1))
        else
            failed_count=$((failed_count + 1))
            info "FAILED installing \$$namespace.$name -- see error above"
        fi
        continue
    fi

    # setuid=true and we're not root: build it now (as invoking_user, no
    # privilege needed for a plain build), install it right away WITHOUT the
    # setuid bit (per-user, exactly like any other native command -- so
    # $namespace.$name actually works after just this one, non-root run,
    # instead of being entirely missing until a separate privileged pass --
    # the regression this script used to have: setuid = true meant "skip
    # installing this at all", when it should only ever mean "this crate
    # CAN be upgraded to a setuid, system-wide install, offer that"), then
    # ALSO print the optional, privileged follow-up command that performs
    # that upgrade from the exact binary just built (no second build step
    # needed for it).
    if [ "$toolchain_ok" != true ]; then
        info "skipping \$$namespace.$name entirely (needs a build; no usable Rust toolchain for $invoking_user) -- install a toolchain, then re-run this script to get a working (non-setuid) \$$namespace.$name, with an optional --setuid upgrade command printed afterward"
        printf '%s\n' "# \$$namespace.$name: could not build -- no usable Rust toolchain for $invoking_user; install one, then re-run scripts/install.sh" >>"$followups_file"
        continue
    fi
    info "\$$namespace.$name declares setuid = true -- building it now as $invoking_user..."
    bin_path=$(cargo_build_release_bin_path "$member_dir/Cargo.toml" "$pkg")
    signature_path="$member_dir/$name.signature"
    [ -f "$signature_path" ] || die "expected signature file $signature_path for \$$namespace.$name not found"

    info "installing \$$namespace.$name from $member_dir as $invoking_user (without --setuid, so it works immediately for you)..."
    if "$install_native_command_sh" --binary "$bin_path" --signature "$signature_path" --namespace "$namespace" --name "$name"; then
        installed_count=$((installed_count + 1))
    else
        failed_count=$((failed_count + 1))
        info "FAILED installing \$$namespace.$name -- see error above"
    fi

    if system_setuid_root_usable; then
        # The per-user, non-setuid copy just installed immediately above
        # (so $namespace.$name works right away for $invoking_user) would
        # otherwise permanently SHADOW the system-wide, setuid copy this
        # follow-up command is about to install, via crush's own
        # module-merge precedence (a per-user entry wins over a system-wide
        # one on a name collision -- see crush-lang/src/modules.rs) --
        # exactly the false-success this command's own whole purpose is to
        # avoid. The printed command removes it FIRST (as root, so it can
        # remove invoking_user's own files regardless of their ownership;
        # `rm -f` is a no-op if it's already gone by the time this is
        # eventually run), joined with `&&` so a failed removal stops the
        # command before it can ever report "installed and verified
        # setuid-root" while that stale per-user copy is still in the way.
        # $invoking_home's own per-user module root is computed the exact
        # same way this run just used to install that copy (this run IS
        # invoking_user, non-root, so $HOME/$XDG_CONFIG_HOME here already
        # are invoking_user's own).
        user_root="${XDG_CONFIG_HOME:-$invoking_home/.config/crush}"
        user_exec_path="$user_root/modules/$namespace/$name.exec"
        user_signature_path="$user_root/modules/$namespace/$name.signature"
        printf '%s\n' "sudo rm -f '$user_exec_path' '$user_signature_path' && sudo $install_native_command_sh --binary '$bin_path' --signature '$signature_path' --namespace '$namespace' --name '$name' --root '$system_module_root' --setuid" >>"$followups_file"
    else
        printf '%s\n' "# \$$namespace.$name is already installed above (non-setuid, per-user). A --setuid, system-wide upgrade under $system_module_root is NOT available on this platform: an ancestor directory above it is a symlink (e.g. macOS's own /etc, a symlink to /private/etc), which install-native-command.sh's own --setuid ancestor check always refuses -- see its --help for details." >>"$followups_file"
    fi
done <<<"$native_commands_list"
fi

if [ "$discovered_count" -eq 0 ]; then
    if [ "$skip_native_command_installs" = true ]; then
        info "native-command install skipped entirely this run (see message above); not reporting a crate count"
    else
        info "no native-command crates found in the workspace (no member has a [package.metadata.native-command] table)"
    fi
fi

echo >&2
info "=== summary ==="
if [ "$toolchain_ok" = true ]; then
    info "Rust toolchain: OK for $invoking_user"
else
    info "Rust toolchain: NOT checked/bootstrapped (see message above)"
fi
info "native commands installed this run: $installed_count"
if [ "$failed_count" -gt 0 ]; then
    info "native commands that FAILED to install this run: $failed_count"
fi
if [ "$shadow_warning_count" -gt 0 ]; then
    info "!!! WARNING: $shadow_warning_count stale per-user copy/copies could NOT be removed -- the corresponding native command(s) may STILL be shadowed by them and NOT actually running with the elevated behavior just installed above, despite the install itself succeeding. See the specific 'rm -f' command(s) printed above and run them manually, then re-verify with a real invocation as the affected user."
fi
if [ -s "$followups_file" ]; then
    info "optional, privileged (--setuid) upgrade commands (and/or notes on why one isn't available) for native commands that declare setuid = true:"
    while IFS= read -r cmd; do
        info "  $cmd"
    done <"$followups_file"
    info "Every such command is already installed above, non-setuid, and works as-is. Run a command above (already built -- no rebuild needed) only if you specifically want that one upgraded to a system-wide, setuid-root install, or re-run this whole script under sudo to do every native-command install, setuid or not, system-wide in one privileged pass."
fi
rm -f "$followups_file"

if [ "$failed_count" -gt 0 ] || [ "$shadow_warning_count" -gt 0 ]; then
    return 1
fi
return 0
}

if [ "${INSTALL_SH_NO_MAIN:-}" != "1" ]; then
    main "$@"
    exit $?
fi
