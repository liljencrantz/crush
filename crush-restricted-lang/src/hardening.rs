//! Resource-limit self-hardening for native-command binaries.
//!
//! Ported here verbatim from `crush-lang::native_hardening` (same security
//! logic, unchanged -- only the error type touches `crush_restricted_lang`'s
//! own `RestrictedResult` instead of `crush_lang::errors::CrushResult`, since
//! this crate has no real dependency on `crush-lang` at all, see this
//! crate's own top-of-file doc comment): `native-procs`/`native-threads`
//! used to depend on `crush-lang` directly just for this one module, which
//! defeated the whole point of the rest of this crate's own narrowing
//! work (`RestrictedValue`/`RestrictedError`) -- a real dependency on crush-lang
//! at all, for anything, still compiles its entire source as part of
//! those binaries' own build.
//!
//! Since then this copy has diverged on purpose: it has the two-step
//! privilege drop (`drop_to_real_identity_temporarily` /
//! `drop_to_real_identity_permanently`) and a `close_inherited_fds` that
//! closes every inherited fd regardless of its number. `crush-lang`'s old
//! copy is not used by any native command.
//!
//! This is the sibling of `crush-lang::serialization`'s
//! `read_native_request_auto`/`read_native_request_restricted`: that pair defends a
//! setuid-eligible native command against a malicious or merely careless *caller*
//! (never trusting that crush's own client-side argument binding already enforced
//! the restricted-deserialization rules). This module instead defends against
//! whatever this *process itself* happened to inherit -- its own resource limits --
//! regardless of what spawned it or what environment it was handed. The two are
//! deliberately independent: a real-world setuid program does its own internal
//! environment sanitization rather than relying on whatever invoked it to have been
//! nice, and that applies just as much to rlimits as it does to argument
//! deserialization.
//!
//! [`harden_resource_limits`] is meant to be the very first thing a native
//! command's own `main()` calls -- before reading its request
//! (`read_native_request`/`read_native_request_auto`), before any other setup --
//! so that even a bug or exploit reached later in the same process runs under tight
//! ceilings rather than whatever limits (possibly unlimited) it happened to inherit.
//! This applies unconditionally, not just under setuid: it's ordinary defensive
//! hygiene for *any* native command, since a bug in one is still a bug whether or
//! not the binary is ever installed setuid-root by an administrator.

use crate::errors::{RestrictedResult, io_error};
use nix::libc;
use std::mem::MaybeUninit;

/// Maximum number of simultaneously open file descriptors a native command is
/// allowed after hardening.
///
/// `native-procs` (the one real native command that exists today, implementing
/// `$host.procs`) is the empirical basis for this number: it enumerates every
/// process on the host via `sysinfo::System::refresh_all()`, which opens and
/// closes `/proc/<pid>/...` entries (Linux) or issues `sysctl`/Mach calls
/// (macOS) *sequentially*, one process at a time, never holding more than a
/// handful of descriptors open at once regardless of how many processes exist
/// in total -- confirmed by running it, with this exact limit already in
/// force, against a real, busy machine with over a thousand live processes
/// (see this crate's own tests and `tests/host_procs_is_a_real_native_command.
/// crush`), and genuinely enumerating every one of them correctly. 16 leaves
/// headroom above that handful for the command's own stdin/stdout/stderr and
/// whatever shared libraries it has mapped, while still being a tight ceiling
/// relative to a typical inherited soft limit (often in the tens of
/// thousands, sometimes unlimited) -- tightened from an earlier, looser 128
/// once the real, observed high-water mark (well under even this) was
/// confirmed directly rather than estimated.
pub const MAX_OPEN_FILES: libc::rlim_t = 16;

// Deliberately no `RLIMIT_NPROC` here: an earlier revision of this module lowered
// it to 16, reasoning that no native command forks and a low cap makes a
// fork-bomb-style exploit pointless. That reasoning doesn't survive contact with
// Linux. Two independent problems, either one fatal on its own:
//
// - On Linux, `RLIMIT_NPROC` counts *threads belonging to the real uid*, not
//   descendants of this process -- it is not a process-tree limit at all. An
//   ordinary, non-root user already owns far more than 16 threads system-wide
//   (every other process they're running) before `native-procs` ever starts, so
//   this limit was being hit immediately, by construction, for every normal
//   invocation -- not just some adversarial corner case. Concretely,
//   `native-procs` itself spawns its own response-writer thread
//   (`serialize_writer`) and row-producer thread (`build_result`), and the
//   second or third thread spawn after a low `RLIMIT_NPROC` was already in force
//   failed with `EAGAIN` and panicked. Confirmed in a real Linux container: works
//   as root (root is exempt, see below), panics as an ordinary non-root user who
//   already owns ~25 threads before `native-procs` even starts.
// - Separately, and independently fatal to this limit's own stated purpose: root
//   is entirely exempt from `RLIMIT_NPROC` on Linux (`man 2 setrlimit`:
//   `RLIMIT_NPROC` is not enforced for processes with `CAP_SYS_RESOURCE` /
//   `CAP_SYS_ADMIN`, which a setuid-root process has). The exact scenario this
//   limit was supposedly defending -- a native command installed setuid-root --
//   is the one scenario in which this limit provides *zero* protection at all.
//
// So this limit breaks the common case and doesn't protect the threat model it
// was added for. Rather than picking a "safer" number or special-casing it per
// platform, the finding is that an `RLIMIT_NPROC` clamp doesn't achieve anything
// useful here at all, so it's simply not one of the limits this module lowers.
// `RLIMIT_CORE`/`RLIMIT_MEMLOCK`/`RLIMIT_AS`/`RLIMIT_FSIZE`/`RLIMIT_NOFILE` remain
// -- none of them share either problem (none are counted per-real-uid across the
// whole system, and none exempt root).

/// Maximum virtual address space (in bytes) a native command is allowed to
/// map after hardening: 128 MiB.
///
/// `native-procs` is again the empirical basis: enumerating and serializing a
/// full process table of over a thousand real, live processes on this
/// project's own development machine, and in a real Linux container, peaked
/// at a small fraction of this -- see this module's own tests and the manual
/// verification recorded in
/// `docs/superpowers/plans/native-command-hardening-report.md`. 128 MiB
/// includes real, inherent overhead this module doesn't otherwise control --
/// the dynamic linker, loaded shared libraries, and a default-sized stack
/// reservation per thread this binary spawns (`main`, the row-producing
/// thread, `serialize_writer`'s own background writer, and the
/// wait-for-child thread) -- confirmed directly to still leave real headroom
/// above that baseline, not just assumed to.
///
/// This limit (`RLIMIT_AS`) is the one entry in this module's table that
/// genuinely can't be enforced on every platform this project supports --
/// and, unlike every other limit here, `harden_resource_limits` doesn't even
/// *attempt* it on macOS at all (see that function's own `#[cfg(not(target_os
/// = "macos"))]` guard). An earlier revision of this doc comment claimed
/// macOS's kernel (XNU) "refuses every attempt to set it at all, always
/// failing with EINVAL" -- that claim was wrong about the actual mechanism,
/// confirmed by a real review: XNU's `setrlimit` only rejects an `RLIMIT_AS`
/// value *below the process's own current mapped virtual size*, not every
/// value unconditionally (the shell's own `ulimit -v`, which calls the
/// identical `setrlimit(2)` under the hood, demonstrates the same thing: it
/// fails for a low target, not for every target). In practice, though, that
/// distinction doesn't help this module any: an ordinary native command's
/// mapped virtual size (dynamic linker, loaded shared libraries, thread
/// stacks, ...) is reliably already well above any ceiling that would
/// actually be "low" in the sense this module cares about, so this call
/// would predictably fail here regardless -- and doing so on *every single*
/// `$host.procs` invocation on macOS (this project's primary dev platform)
/// produced constant, expected, and therefore uninformative warning noise.
/// Since the failure is both expected and unavoidable for any choice of
/// target this module would plausibly make, skipping the attempt entirely on
/// macOS is simpler and quieter than attempting it and then having to
/// recognize and suppress its one, already-understood failure mode. On
/// Linux, where the kernel does enforce `RLIMIT_AS` against this module's
/// chosen target without that caveat, this cap is attempted and takes effect
/// for real.
pub const MAX_ADDRESS_SPACE_BYTES: libc::rlim_t = 128 * 1024 * 1024;

/// Maximum size (in bytes) of a single file a native command is allowed to
/// create/grow after hardening: 256 MiB. No native command that exists today
/// writes files at all; this is a moderate ceiling, not a tight one, in case a
/// future one legitimately needs to (e.g. writing a modest log or report).
pub const MAX_FILE_SIZE_BYTES: libc::rlim_t = 256 * 1024 * 1024;

/// Maximum amount of memory (in bytes) a native command is allowed to lock
/// into physical RAM (`mlock`/`mlockall`) after hardening. No native command
/// has any legitimate reason to lock pages, so this is zero, with no
/// exceptions.
pub const MAX_LOCKED_MEMORY_BYTES: libc::rlim_t = 0;

/// The pure clamping arithmetic `try_lower!` applies before ever calling
/// `setrlimit(2)`: given the limit's `current` (soft, hard) pair (as already
/// read back via `getrlimit(2)`) and the `desired` (soft, hard) pair this
/// module wants to lower it to, computes the actual pair that will be
/// requested -- never a hard limit above whatever hard limit is already in
/// force (an unprivileged process can never raise its own hard limit, so
/// asking for one above the current value would just fail outright), and
/// never a soft limit above the hard limit that results -- and, just as
/// importantly, never a soft limit *above whatever soft limit the caller
/// already had in force*: only `current`'s hard limit was considered here
/// until a real review found this function could actually *raise* an
/// inherited, deliberately-lower soft limit (e.g. a caller that had already
/// soft-limited `RLIMIT_FSIZE` to 1 MiB would have that raised to this
/// module's own, much larger, 256 MiB target) -- exactly backwards from the
/// entire point of this module, which is to only ever shrink limits, never
/// grow them. The computed soft limit is therefore the minimum of three
/// things: the desired target, the resulting target hard limit, and
/// whatever soft limit was already in force.
///
/// Split out from `try_lower!` specifically so this clamping logic has its
/// own plain, deterministic identity that a test can exercise with made-up
/// `(soft, hard)` numbers -- no real `getrlimit`/`setrlimit` syscall, and so
/// no mutation of this *test process's* own real, shared resource limits.
/// That distinction matters here in a way it doesn't for most pure-logic
/// splits elsewhere in this codebase (e.g. `native_exec.rs`'s own
/// `is_owned_by_root`/`has_setuid_bit`, which only ever compare plain
/// integers): an rlimit is genuine, kernel-level, process-wide state that
/// `cargo test`'s single shared test binary process carries for the rest of
/// its life once actually lowered -- confirmed the hard way during this
/// module's own development, when calling `harden_resource_limits` for real
/// from inside a `#[test]` intermittently broke an unrelated, otherwise
/// passing test elsewhere in the same binary (`RLIMIT_NOFILE` clamped down
/// to this module's own low production value starved whatever that other
/// test needed). See
/// `harden_resource_limits_actually_lowers_every_limit_it_claims_to`'s own
/// doc comment for how the one test that *does* need to confirm the real
/// syscall path works end-to-end avoids that same trap.
fn clamp_target(
    current: (libc::rlim_t, libc::rlim_t),
    desired: (libc::rlim_t, libc::rlim_t),
) -> (libc::rlim_t, libc::rlim_t) {
    let (current_soft, current_hard) = current;
    let (soft, hard) = desired;
    let target_hard = if current_hard == libc::RLIM_INFINITY {
        hard
    } else {
        hard.min(current_hard)
    };
    let mut target_soft = soft.min(target_hard);
    // Same `RLIM_INFINITY`-is-a-sentinel treatment as `target_hard` above: a
    // current soft limit of "infinity" means "no ceiling in force", not a
    // literal huge number to clamp against (even though its bit pattern
    // would happen to produce the same answer via a plain `.min()` here too
    // -- see `clamp_target_treats_rlim_infinity_as_no_ceiling_at_all`'s own
    // comment for why that's treated as an accident, not a guarantee, to
    // rely on).
    if current_soft != libc::RLIM_INFINITY {
        target_soft = target_soft.min(current_soft);
    }
    (target_soft, target_hard)
}

/// Attempts to lower a single resource limit (one of the `libc::RLIMIT_*`
/// constants) to `(soft, hard)`, via `clamp_target` above, against whatever
/// hard (and now soft -- see `clamp_target`'s own doc comment) limit the
/// process already has; on any failure, pushes a `"<name>: <error>"` string
/// onto `failures` (from the enclosing `harden_resource_limits` call) instead
/// of returning a `Result`, matching every call site's own "record and keep
/// trying the rest" behavior.
///
/// This is a macro, not a function, specifically so `$resource`'s type is
/// never written out by hand anywhere in this module: a macro's substituted
/// expression is type-checked only after expansion, separately at each call
/// site, against whatever `libc::getrlimit`/`libc::setrlimit` actually
/// require on the platform being compiled for -- there is no function
/// signature left for a hand-typed annotation to drift out of sync with.
/// That distinction is real, not stylistic: glibc declares
/// `getrlimit`/`setrlimit`'s resource parameter as `__rlimit_resource_t` (a
/// `c_uint`), while macOS/BSD/musl declare it as a plain `c_int`. An earlier
/// revision of this module was a plain `fn` hand-typing this parameter as
/// `libc::c_int`, which happened to be correct on macOS (this project's
/// primary dev platform) but failed to compile on Linux/glibc at all (8x
/// `E0308`, one per call site, confirmed in a real `rust:latest` container).
/// Each `libc::RLIMIT_*` constant passed in below is already declared, by
/// `libc` itself, with exactly the type `getrlimit`/`setrlimit` want on
/// whatever platform is being compiled for -- so simply never naming that
/// type at all, and letting each expansion site's own ordinary inference
/// pick it up from the constant, is both simpler and impossible to drift out
/// of sync again.
macro_rules! try_lower {
    ($failures:expr, $name:expr, $resource:expr, $soft:expr, $hard:expr) => {{
        let mut current = MaybeUninit::<libc::rlimit>::uninit();
        // Safety: `current` is a valid, properly-sized, properly-aligned
        // `MaybeUninit<libc::rlimit>` whose pointer is passed as the
        // required out-parameter -- exactly `getrlimit(2)`'s documented
        // contract.
        let res = unsafe { libc::getrlimit($resource, current.as_mut_ptr()) };
        if res != 0 {
            $failures.push(format!("{}: {}", $name, std::io::Error::last_os_error()));
        } else {
            // Safety: `getrlimit` returned success above, so the kernel has
            // fully initialized `current`.
            let current = unsafe { current.assume_init() };
            let (target_soft, target_hard) =
                clamp_target((current.rlim_cur, current.rlim_max), ($soft, $hard));
            let new_limit = libc::rlimit {
                rlim_cur: target_soft,
                rlim_max: target_hard,
            };
            // Safety: same contract as `getrlimit` above, but for the
            // in-parameter `setrlimit(2)` takes instead.
            let res = unsafe { libc::setrlimit($resource, &new_limit) };
            if res != 0 {
                $failures.push(format!("{}: {}", $name, std::io::Error::last_os_error()));
            }
        }
    }};
}

/// Clamps this process's own resource limits down to low, safe defaults,
/// regardless of whatever it inherited from its caller.
///
/// Meant to be called **exactly once, as the very first thing** a native
/// command's own `main()` does -- before reading its request, before any
/// other setup of any kind. The whole point is to shrink the window in which
/// a bug or exploit reached anywhere later in this same process (while
/// parsing a malformed request, while formatting a result, anywhere) has
/// access to the generous limits (often effectively unlimited) a native
/// command's caller, shell, or container might otherwise have handed it.
///
/// This is applied unconditionally -- not gated on whether this process
/// happens to be running setuid. A bug in a native command is still a bug
/// whether or not that particular binary is ever installed setuid-root by an
/// administrator, so every native command gets this hardening, not just a
/// setuid-eligible one.
///
/// `RLIMIT_CORE` is always driven to exactly zero: a setuid process dumping
/// core is a classic way to leak sensitive memory contents (environment
/// variables, freed-but-not-zeroed buffers, ...) to an unprivileged local
/// reader who can later read the core file, and there is never a legitimate
/// reason for a native command to need one. Every other limit lowered here
/// follows the same "fail gracefully, never panic" rule as everything else in
/// this function: if the underlying platform refuses one particular
/// `setrlimit(2)` call (an unusual sandbox, a resource the kernel doesn't
/// recognize, ...), that failure is recorded and every other limit is still
/// attempted -- a native command that can't lower, say, `RLIMIT_MEMLOCK` on
/// some exotic platform shouldn't have that also silently prevent it from
/// zeroing `RLIMIT_CORE`. If anything at all failed, the aggregate error is
/// returned (never panicked) so the caller (a native command's own `main()`)
/// can decide how to react -- today, `native-procs` logs it to stderr and
/// proceeds rather than refusing to run at all, since a hardening failure on
/// some unusual host is a worse failure mode for an ordinary, non-setuid
/// invocation than running slightly less hardened.
pub fn harden_resource_limits() -> RestrictedResult<()> {
    let mut failures: Vec<String> = Vec::new();

    // Non-negotiable, no exceptions: see this function's own doc comment.
    try_lower!(failures, "RLIMIT_CORE", libc::RLIMIT_CORE, 0, 0);
    try_lower!(
        failures,
        "RLIMIT_NOFILE",
        libc::RLIMIT_NOFILE,
        MAX_OPEN_FILES,
        MAX_OPEN_FILES
    );
    // No `RLIMIT_NPROC` here -- see the doc comment just above
    // `MAX_OPEN_FILES`'s own declaration for why a thread/process-count
    // limit was deliberately removed rather than just re-tuned.
    //
    // `RLIMIT_AS` is skipped entirely on macOS -- see `MAX_ADDRESS_SPACE_BYTES`'s
    // own doc comment for why attempting it there is pointless rather than
    // merely "sometimes fails".
    #[cfg(not(target_os = "macos"))]
    try_lower!(
        failures,
        "RLIMIT_AS",
        libc::RLIMIT_AS,
        MAX_ADDRESS_SPACE_BYTES,
        MAX_ADDRESS_SPACE_BYTES
    );
    try_lower!(
        failures,
        "RLIMIT_FSIZE",
        libc::RLIMIT_FSIZE,
        MAX_FILE_SIZE_BYTES,
        MAX_FILE_SIZE_BYTES
    );
    try_lower!(
        failures,
        "RLIMIT_MEMLOCK",
        libc::RLIMIT_MEMLOCK,
        MAX_LOCKED_MEMORY_BYTES,
        MAX_LOCKED_MEMORY_BYTES
    );

    if failures.is_empty() {
        Ok(())
    } else {
        io_error(format!(
            "failed to lower resource limit(s): {}",
            failures.join("; ")
        ))
    }
}

/// Clears this process's own entire inherited environment, `chdir`s to `/`,
/// and closes every file descriptor except stdin/stdout/stderr (0, 1, 2) --
/// the counterpart, inside a native command's own process, to the
/// environment allowlist/`chdir`/rlimit hardening `spawn_native_command`
/// (`crush-lang/src/command/native_exec.rs`) used to apply on the *caller*
/// side before being removed as pointless there: an attacker with direct
/// execute access to a setuid binary can simply invoke it directly,
/// bypassing crush (and anything crush applies on its own invocation path)
/// entirely, so none of this can actually be enforced from the caller side
/// against that threat model. "The real defense lives in the binary
/// itself" -- this function, and `harden_resource_limits`, are that
/// defense.
///
/// Meant to be called as early as possible in a native command's own
/// `main()`, before any other thread is spawned. The concern isn't just
/// this process's own code reading a dangerous environment variable
/// directly: a dynamic library loaded via `dlopen` (whether by this
/// binary's own code or by some std/dependency internal triggered by
/// ordinary use, before this function ever gets a chance to run) is
/// itself subject to the *ordinary*, unsanitized environment-based search
/// path resolution (`$LD_LIBRARY_PATH` on Linux, `$DYLD_LIBRARY_PATH`/
/// `$DYLD_FRAMEWORK_PATH` on macOS) -- unlike the *initial* exec-time
/// dynamic linking into this process, which the OS's own loader already
/// sanitizes specially for a setuid/setgid-elevated process.
///
/// No native command that exists today has any legitimate need for a
/// single environment variable, a specific working directory, or any fd
/// beyond its own stdin/stdout/stderr (plus, for `native-ping`, its own raw
/// socket -- see `keep_fds` below) -- so clearing all of it, rather than
/// trying to enumerate and allowlist whatever subset might plausibly be
/// safe, is both the simplest and the most conservative thing to do.
///
/// Environment clearing and `chdir` are best-effort (there is nothing a
/// caller could usefully do differently if `chdir("/")` failed, and it
/// should never fail on a sane system). Closing inherited fds is **not**
/// best-effort: an inherited fd surviving into a setuid process is a real
/// security property violation, so a failure there (see
/// `close_inherited_fds`) is returned as an `Err`, which every caller
/// treats as fatal.
///
/// `keep_fds` is almost always empty (`native-procs`/`native-threads` both
/// pass `&[]`): those two create no fd of their own before this runs, so
/// there's nothing to preserve. `native-ping` is the one caller that
/// passes its own raw ICMP socket's fd here -- that socket has to be
/// created *before* privilege is dropped (it's the one operation in that
/// whole binary that needs root at all), which means it already exists,
/// open, by the time this function's own fd-closing sweep would otherwise
/// close it along with everything else `>= 3`.
pub fn harden_process_environment(keep_fds: &[libc::c_int]) -> RestrictedResult<()> {
    // Safety: `std::env::remove_var` is unsafe only because it's unsound to
    // call concurrently with something else reading/writing the process
    // environment (another thread calling `std::env::var`/`vars`, or any C
    // library code reading `environ` directly) -- this function is meant to
    // run before any other thread has been spawned (the request-reading and
    // row-producing threads `native-procs` itself spawns, for example, both
    // start later), so there is nothing else in this process that could be
    // racing this loop.
    for (key, _) in std::env::vars_os() {
        unsafe {
            std::env::remove_var(key);
        }
    }

    let _ = std::env::set_current_dir("/");

    close_inherited_fds(keep_fds)
}

/// Normalizes `keep_fds` into a sorted, deduplicated list of fds `>= 3`
/// (stdio is always kept anyway, and a negative fd isn't a real fd), then
/// splits "every fd number `>= 3`" into the finite ranges *between* kept
/// fds (each an inclusive `(first, last)` pair) plus the first fd number of
/// the final, open-ended range above the highest kept fd. Pure arithmetic,
/// split out so it can be tested directly.
///
/// E.g. `keep_fds = [7, 5]` gives `([(3, 4), (6, 6)], 8)`: close 3-4, close
/// 6, then close everything from 8 upward.
#[cfg(any(
    test,
    target_os = "linux",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
fn ranges_to_close(keep_fds: &[libc::c_int]) -> (Vec<(libc::c_int, libc::c_int)>, libc::c_int) {
    let mut keep: Vec<libc::c_int> = keep_fds.iter().copied().filter(|fd| *fd >= 3).collect();
    keep.sort_unstable();
    keep.dedup();
    let mut ranges = Vec::new();
    let mut next = 3;
    for fd in keep {
        if fd > next {
            ranges.push((next, fd - 1));
        }
        // Can't overflow in practice (the kernel caps fd numbers far below
        // `c_int::MAX`), but saturate rather than risk a debug-build panic.
        next = fd.saturating_add(1);
    }
    (ranges, next)
}

/// Closes **every** open fd `>= 3` except those listed in `keep_fds` --
/// regardless of its number, of the current `RLIMIT_NOFILE` soft or hard
/// limit, or of how high an fd number an attacker managed to plant before
/// exec'ing this (setuid) process.
///
/// One function, one platform-specific implementation per supported OS
/// family, since there's no single portable primitive for this:
///
/// - **Linux**: the `close_range(2)` syscall, which closes an entire fd
///   range in one call, called once per gap between kept fds plus once,
///   open-ended (`last = u32::MAX`), above the highest kept fd. Called via
///   raw `syscall(SYS_close_range, ...)` rather than glibc's own
///   `close_range()` wrapper so this binary doesn't require glibc >= 2.34 at
///   runtime. If the kernel doesn't support it (pre-5.9 kernels give
///   `ENOSYS`; a seccomp filter might give `EPERM`), falls back to listing
///   `/proc/self/fd` and closing each fd found there.
/// - **macOS**: no `close_range`/`closefrom` exists, so this lists the
///   process's own *actually open* fds via `proc_pidinfo(PROC_PIDLISTFDS)`
///   and closes each one, re-listing afterward to confirm nothing (other
///   than stdio and `keep_fds`) remains -- never a blind loop over fd
///   numbers bounded by some guessed upper limit (that is exactly the bug
///   the previous implementation had: it stopped at `min(RLIMIT_NOFILE,
///   65536)`).
/// - **FreeBSD/OpenBSD/NetBSD/DragonFly**: `closefrom(3)` for the open-ended
///   range, plain `close()` for the (small, bounded by the highest kept fd)
///   gaps below it. No such target is built or tested by this project today;
///   this exists so a port doesn't silently inherit a broken fallback.
///
/// Any other target fails to compile (see the `compile_error!` below)
/// rather than silently getting an fd-closing implementation that might not
/// close everything.
///
/// Must be called while this process is still single-threaded (true of
/// every caller: it's part of `harden_process_environment`, which runs at
/// the top of `main`), so no other thread can open, or be relying on, an fd
/// while this runs.
pub(crate) fn close_inherited_fds(keep_fds: &[libc::c_int]) -> RestrictedResult<()> {
    #[cfg(target_os = "linux")]
    {
        linux_fds::close_inherited_fds(keep_fds)
    }
    #[cfg(target_os = "macos")]
    {
        macos_fds::close_inherited_fds(keep_fds)
    }
    #[cfg(any(
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        bsd_fds::close_inherited_fds(keep_fds)
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
compile_error!(
    "crush-restricted-lang's close_inherited_fds has no implementation for this target OS -- \
     add one that provably closes every inherited fd before building a native command here"
);

#[cfg(target_os = "linux")]
mod linux_fds {
    use super::ranges_to_close;
    use crate::errors::{RestrictedResult, io_error};
    use nix::libc;

    pub(super) fn close_inherited_fds(keep_fds: &[libc::c_int]) -> RestrictedResult<()> {
        let (ranges, open_ended_start) = ranges_to_close(keep_fds);
        let all = ranges
            .iter()
            .map(|(first, last)| (*first as libc::c_uint, *last as libc::c_uint))
            .chain(std::iter::once((open_ended_start as libc::c_uint, libc::c_uint::MAX)));
        for (first, last) in all {
            // Safety: `close_range(first, last, 0)` takes plain integers and
            // only ever closes fds; no memory is passed to the kernel.
            let res = unsafe { libc::syscall(libc::SYS_close_range, first, last, 0 as libc::c_uint) };
            if res != 0 {
                // ENOSYS (kernel < 5.9), or EPERM from a seccomp filter:
                // fall back to enumerating what's actually open.
                return close_via_proc_self_fd(keep_fds);
            }
        }
        Ok(())
    }

    /// Fallback for kernels without `close_range`: lists `/proc/self/fd`
    /// (every fd actually open, whatever its number) and closes each one
    /// `>= 3` not in `keep_fds`. If `/proc` isn't available at all, returns
    /// an error rather than guessing -- there is no other reliable way to
    /// enumerate open fds on Linux.
    pub(super) fn close_via_proc_self_fd(keep_fds: &[libc::c_int]) -> RestrictedResult<()> {
        let fds: Vec<libc::c_int> = match std::fs::read_dir("/proc/self/fd") {
            Ok(dir) => dir
                .filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().to_str().and_then(|s| s.parse().ok()))
                .collect(),
            Err(e) => {
                return io_error(format!(
                    "close_range is unavailable and /proc/self/fd could not be read ({}) -- \
                     refusing to continue with possibly-inherited fds still open",
                    e
                ));
            }
        };
        // The directory handle `read_dir` used is already closed here (the
        // iterator was consumed and dropped above); its fd number may appear
        // in `fds`, and closing it again is a harmless EBADF since nothing
        // else can have reused the number in this single-threaded window.
        for fd in fds {
            if fd >= 3 && !keep_fds.contains(&fd) {
                unsafe {
                    libc::close(fd);
                }
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod macos_fds {
    use crate::errors::{RestrictedResult, io_error};
    use nix::libc;

    /// Every fd currently open in this process, via
    /// `proc_pidinfo(getpid(), PROC_PIDLISTFDS)`. The kernel reports how
    /// many bytes it filled in; a buffer that came back completely full
    /// might have been truncated, so that case retries with a bigger one.
    fn list_open_fds() -> RestrictedResult<Vec<libc::c_int>> {
        let pid = unsafe { libc::getpid() };
        let entry_size = std::mem::size_of::<libc::proc_fdinfo>();
        // With a null buffer, `proc_pidinfo` returns the size needed (plus
        // some slack the kernel itself adds) for the current fd table.
        let hint = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        if hint < 0 {
            return io_error(format!(
                "proc_pidinfo(PROC_PIDLISTFDS) size query failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut capacity = (hint as usize / entry_size).max(64) + 64;
        loop {
            let mut buf: Vec<libc::proc_fdinfo> = Vec::with_capacity(capacity);
            let buf_bytes = (capacity * entry_size) as libc::c_int;
            // Safety: `buf` has room for `capacity` entries, `buf_bytes`
            // bytes in total, which is exactly what's passed as the size.
            let filled = unsafe {
                libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, buf.as_mut_ptr().cast(), buf_bytes)
            };
            if filled < 0 {
                return io_error(format!(
                    "proc_pidinfo(PROC_PIDLISTFDS) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            let count = filled as usize / entry_size;
            if count >= capacity {
                // Possibly truncated: retry with more room.
                capacity *= 2;
                continue;
            }
            // Safety: the kernel fully initialized the first `count` entries.
            unsafe { buf.set_len(count) };
            return Ok(buf.iter().map(|info| info.proc_fd).collect());
        }
    }

    pub(super) fn close_inherited_fds(keep_fds: &[libc::c_int]) -> RestrictedResult<()> {
        let should_close = |fd: &libc::c_int| *fd >= 3 && !keep_fds.contains(fd);
        for fd in list_open_fds()?.into_iter().filter(should_close) {
            unsafe {
                libc::close(fd);
            }
        }
        // Verify against a fresh listing rather than trusting every
        // `close()` worked.
        let survivors: Vec<libc::c_int> = list_open_fds()?.into_iter().filter(should_close).collect();
        if !survivors.is_empty() {
            return io_error(format!(
                "inherited fd(s) {:?} still open after closing -- refusing to continue",
                survivors
            ));
        }
        Ok(())
    }
}

#[cfg(any(
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
mod bsd_fds {
    use super::ranges_to_close;
    use crate::errors::RestrictedResult;
    use nix::libc;

    pub(super) fn close_inherited_fds(keep_fds: &[libc::c_int]) -> RestrictedResult<()> {
        let (ranges, open_ended_start) = ranges_to_close(keep_fds);
        // The finite gaps are bounded above by the highest kept fd, a real,
        // already-open fd of this process's own -- so this loop is small.
        for (first, last) in ranges {
            for fd in first..=last {
                unsafe {
                    libc::close(fd);
                }
            }
        }
        // `closefrom` returns `void` on FreeBSD and `int` elsewhere; it
        // cannot meaningfully fail for a valid, non-negative `lowfd`.
        unsafe {
            let _ = libc::closefrom(open_ended_start);
        }
        Ok(())
    }
}

/// **Temporary** privilege drop: reduces this process's *effective* uid/gid
/// to its real (unprivileged) uid/gid and clears its supplementary groups,
/// while **deliberately leaving the saved set-user-ID at 0**.
///
/// After this returns, the process is *not* permanently unprivileged: any
/// code running in it can still regain root with a single `seteuid(0)`
/// (POSIX: an unprivileged `seteuid` may set the effective uid to the saved
/// set-user-ID). That is the whole point -- it's what lets exactly one later,
/// narrowly-bracketed operation re-elevate via [`TemporaryRoot`] -- and it is
/// also exactly why every caller of this function **must** call
/// [`drop_to_real_identity_permanently`] as soon as that one operation is
/// done. A native command with no later privileged operation (like
/// `native-ping`) must not call this at all: it calls
/// `drop_to_real_identity_permanently` directly.
///
/// Used by `native-procs`/`native-threads`: called at the top of `main`, so
/// that parsing the untrusted request off stdin runs with euid != 0; then the
/// one listing operation re-elevates via `TemporaryRoot`; then
/// `drop_to_real_identity_permanently` runs before any row is built.
///
/// Implemented with `setgroups(0)`, `setegid`, `seteuid` -- *not*
/// `setresuid`/`setresgid`, which would clear the saved ids too. The order
/// matters: `setgroups` needs privilege to call at all, so it has to happen
/// before euid is reduced.
///
/// A process that isn't running with euid 0 (the ordinary, non-setuid
/// install) is left untouched: there's nothing to drop, and `setgroups`
/// would fail for lack of privilege anyway.
///
/// Fails loudly (returns `Err`) on the first failing step, and reads back
/// `geteuid`/`getegid` afterward rather than trusting the syscalls'
/// return values -- a caller that kept running at full privilege after a
/// silently failed drop would be worse off than one that refused to run.
pub fn drop_to_real_identity_temporarily() -> RestrictedResult<()> {
    if unsafe { libc::geteuid() } != 0 {
        return Ok(());
    }

    let real_uid = unsafe { libc::getuid() };
    let real_gid = unsafe { libc::getgid() };

    clear_supplementary_groups()?;

    // Safety: `setegid`/`seteuid` take a plain `gid_t`/`uid_t` value, no
    // further preconditions.
    if unsafe { libc::setegid(real_gid) } != 0 {
        return io_error(format!(
            "failed to drop effective gid to the real gid ({}): {}",
            real_gid,
            std::io::Error::last_os_error()
        ));
    }
    if unsafe { libc::seteuid(real_uid) } != 0 {
        return io_error(format!(
            "failed to drop effective uid to the real uid ({}): {}",
            real_uid,
            std::io::Error::last_os_error()
        ));
    }

    let (euid, egid) = unsafe { (libc::geteuid(), libc::getegid()) };
    if euid != real_uid || egid != real_gid {
        return io_error(format!(
            "temporary privilege drop did not take effect: euid {} egid {} (expected {} {})",
            euid, egid, real_uid, real_gid
        ));
    }
    Ok(())
}

/// **Permanent**, irreversible privilege drop: sets the real, effective
/// **and saved** uid and gid all to the real (unprivileged) uid/gid, and
/// clears the supplementary groups. After this returns `Ok`, no syscall can
/// ever give this process root back for the rest of its life -- and on
/// Linux, the kernel also clears the permitted capability set at this
/// point, since no uid is 0 any more.
///
/// Call it:
/// - in `native-ping`, once, right after creating its raw socket (its only
///   privileged operation), before reading the request;
/// - in `native-procs`/`native-threads`, right after the one `TemporaryRoot`
///   bracketed listing operation finishes, before any row is built or sent
///   (those binaries call [`drop_to_real_identity_temporarily`] at the top of
///   `main` first).
///
/// Works whether the process currently has euid 0 (`native-ping`) or has
/// already been temporarily dropped and still has saved uid 0
/// (`native-procs`/`native-threads`): in the latter case it first
/// re-elevates with `seteuid(0)`, because macOS's `setuid` only resets the
/// saved uid when called with euid 0, and because `setgroups` needs privilege
/// too. Then, in this order (groups and gid while still privileged, uid
/// last):
///
/// 1. `setgroups(0, NULL)`
/// 2. Linux: `setresgid(g, g, g)` / macOS: `setgid(g)` (sets real, effective
///    and saved gid when called with euid 0)
/// 3. Linux: `setresuid(u, u, u)` / macOS: `setuid(u)` (same, for uid)
///
/// Then **verifies** the result instead of trusting return values:
/// - Linux: `getresuid() == (u, u, u)` and `getresgid() == (g, g, g)`;
/// - macOS (no `getresuid`): `getuid()`/`geteuid() == u` and
///   `getgid()`/`getegid() == g`;
/// - every platform: when `u != 0`, a probe `seteuid(0)` must now fail with
///   `EPERM` (and likewise `setegid(0)` when `g != 0`). That probe is the
///   direct check of the property that matters (no way back to root), and
///   on macOS it is the only way to confirm the saved uid was cleared. If a
///   probe *succeeds*, the process has just regained root, so it aborts
///   immediately rather than returning.
///
/// A process that was never elevated (an ordinary, non-setuid install) goes
/// through the same steps: the `seteuid(0)` re-elevation fails with `EPERM`
/// (not an error, there is nothing to drop), the set calls are no-ops, and
/// the verification passes.
///
/// Scope: this handles the setuid-*root* case these binaries are installed
/// with. It does not try to handle a binary that is setuid to some other,
/// non-root user.
pub fn drop_to_real_identity_permanently() -> RestrictedResult<()> {
    let real_uid = unsafe { libc::getuid() };
    let real_gid = unsafe { libc::getgid() };

    // Regain euid 0 if the saved uid still allows it -- see the doc comment.
    if unsafe { libc::geteuid() } != 0 && unsafe { libc::seteuid(0) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EPERM) {
            return io_error(format!("failed to re-elevate before the permanent drop: {}", err));
        }
        // EPERM: the saved uid isn't 0 -- nothing privileged to drop.
    }

    if unsafe { libc::geteuid() } == 0 {
        clear_supplementary_groups()?;
    }

    set_all_gids(real_gid)?;
    set_all_uids(real_uid)?;

    verify_permanently_dropped(real_uid, real_gid)
}

/// `setgroups(0, NULL)`, which clears the supplementary group list. The
/// `ngroups` parameter's type differs across platforms (`c_int` on BSD/macOS,
/// `size_t` on Linux), so `0` is a bare literal the compiler types to match.
fn clear_supplementary_groups() -> RestrictedResult<()> {
    if unsafe { libc::setgroups(0, std::ptr::null()) } != 0 {
        return io_error(format!(
            "failed to clear supplementary groups: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd", target_os = "dragonfly"))]
fn set_all_gids(gid: libc::gid_t) -> RestrictedResult<()> {
    if unsafe { libc::setresgid(gid, gid, gid) } != 0 {
        return io_error(format!(
            "setresgid({0}, {0}, {0}) failed: {1}",
            gid,
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd", target_os = "dragonfly"))]
fn set_all_uids(uid: libc::uid_t) -> RestrictedResult<()> {
    if unsafe { libc::setresuid(uid, uid, uid) } != 0 {
        return io_error(format!(
            "setresuid({0}, {0}, {0}) failed: {1}",
            uid,
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// macOS (and NetBSD) have no `setresuid`/`setresgid`. Their `setgid`/`setuid`
/// set the real, effective and saved id together when called by a privileged
/// process, which `drop_to_real_identity_permanently` guarantees by
/// re-elevating first; the verification step confirms it worked.
#[cfg(any(target_os = "macos", target_os = "netbsd"))]
fn set_all_gids(gid: libc::gid_t) -> RestrictedResult<()> {
    if unsafe { libc::setgid(gid) } != 0 {
        return io_error(format!("setgid({}) failed: {}", gid, std::io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "netbsd"))]
fn set_all_uids(uid: libc::uid_t) -> RestrictedResult<()> {
    if unsafe { libc::setuid(uid) } != 0 {
        return io_error(format!("setuid({}) failed: {}", uid, std::io::Error::last_os_error()));
    }
    Ok(())
}

/// The read-back half of `drop_to_real_identity_permanently`: see its doc
/// comment for exactly what's checked on which platform.
fn verify_permanently_dropped(real_uid: libc::uid_t, real_gid: libc::gid_t) -> RestrictedResult<()> {
    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd", target_os = "dragonfly"))]
    {
        let (mut r, mut e, mut s) = (0, 0, 0);
        if unsafe { libc::getresuid(&mut r, &mut e, &mut s) } != 0 {
            return io_error(format!("getresuid failed: {}", std::io::Error::last_os_error()));
        }
        if (r, e, s) != (real_uid, real_uid, real_uid) {
            return io_error(format!(
                "permanent privilege drop did not take effect: uid r={} e={} s={} (expected all {})",
                r, e, s, real_uid
            ));
        }
        let (mut r, mut e, mut s) = (0, 0, 0);
        if unsafe { libc::getresgid(&mut r, &mut e, &mut s) } != 0 {
            return io_error(format!("getresgid failed: {}", std::io::Error::last_os_error()));
        }
        if (r, e, s) != (real_gid, real_gid, real_gid) {
            return io_error(format!(
                "permanent privilege drop did not take effect: gid r={} e={} s={} (expected all {})",
                r, e, s, real_gid
            ));
        }
    }
    #[cfg(any(target_os = "macos", target_os = "netbsd"))]
    {
        let (r, e) = unsafe { (libc::getuid(), libc::geteuid()) };
        if (r, e) != (real_uid, real_uid) {
            return io_error(format!(
                "permanent privilege drop did not take effect: uid r={} e={} (expected both {})",
                r, e, real_uid
            ));
        }
        let (r, e) = unsafe { (libc::getgid(), libc::getegid()) };
        if (r, e) != (real_gid, real_gid) {
            return io_error(format!(
                "permanent privilege drop did not take effect: gid r={} e={} (expected both {})",
                r, e, real_gid
            ));
        }
    }

    // The direct check: is there any way back? If the real uid is root
    // (root ran this directly) there's nothing to lose, so no probe.
    if real_uid != 0 && unsafe { libc::seteuid(0) } == 0 {
        eprintln!(
            "FATAL: seteuid(0) succeeded after a permanent privilege drop -- the saved uid \
             was not cleared; aborting rather than continue with a recoverable root identity"
        );
        std::process::abort();
    }
    if real_gid != 0 && unsafe { libc::setegid(0) } == 0 {
        eprintln!(
            "FATAL: setegid(0) succeeded after a permanent privilege drop -- the saved gid \
             was not cleared; aborting rather than continue with a recoverable root group"
        );
        std::process::abort();
    }
    Ok(())
}

/// RAII guard that re-elevates this process's own effective uid to root
/// (0) for as long as it's held, and unconditionally drops back to the
/// real uid captured at `acquire` time when dropped -- including when
/// dropped during a panic unwind, via `Drop`, so a panicking privileged
/// operation can never leave this process stuck running elevated for the
/// rest of its life.
///
/// This only works *between* [`drop_to_real_identity_temporarily`] and
/// [`drop_to_real_identity_permanently`]: the temporary drop leaves the saved
/// set-user-ID at 0, which is what makes the re-elevation here possible at
/// all; the permanent drop clears it, after which `acquire` can no longer
/// re-elevate (it then gets `EPERM` and returns a guard holding nothing).
/// That window -- "euid reduced but root still recoverable" -- is exactly
/// what each caller must keep as short as possible: `native-procs` and
/// `native-threads` acquire this guard exactly once, for their one listing
/// operation, and call `drop_to_real_identity_permanently` immediately after
/// the guard is dropped, before any collected data is turned into rows.
///
/// This relies on real POSIX `seteuid` semantics, not a Linux- or BSD-
/// specific trick: a process that calls `seteuid` to drop its own
/// effective uid *while still privileged* leaves its saved-set-user-ID
/// unchanged (POSIX's own wording: "the real user ID and saved
/// set-user-ID shall remain unchanged") -- and a setuid-root exec already
/// set that saved-set-user-ID to 0 at exec time. So a later, *unprivileged*
/// `seteuid(0)` is permitted precisely because 0 equals the saved-set-
/// user-ID, the same mechanism every well-behaved setuid program has
/// always used to drop and later restore its own privilege.
///
/// `seteuid`'s own effect is process-wide, not per-thread: glibc (and every
/// other libc this project targets) synchronizes a uid change across every
/// thread in the process, since POSIX mandates a single uid per process --
/// there is no portable, safe way to have one thread run at root while
/// another, in the same process, does not. Acquiring this guard from
/// `native-procs`'s own row-producing thread therefore does briefly
/// re-elevate the whole process, main thread included -- but only for
/// roughly the duration of the one `sys.refresh_all()` call it brackets,
/// against the alternative this replaces: running at full root privilege
/// for this process's *entire* lifetime, including while parsing an
/// untrusted request from stdin.
/// `None` means `acquire` found this process isn't actually setuid-root-
/// capable at all (the common, non-setuid-install case) -- see `acquire`'s
/// own doc comment for why that's treated as a harmless no-op rather than
/// a failure. `Drop` does nothing for that case either: there was never
/// anything to drop back down.
pub struct TemporaryRoot {
    real_uid: Option<libc::uid_t>,
}

impl TemporaryRoot {
    /// Attempts to re-elevate to euid 0.
    ///
    /// If this process isn't actually setuid-root-capable -- no saved-
    /// set-user-ID of 0 to fall back on, which is exactly the case for a
    /// native command that was simply never installed setuid, the common
    /// case -- `seteuid(0)` fails with `EPERM`, and that specific failure
    /// is treated as a harmless no-op (`Ok`, holding nothing) rather than
    /// an error: this isn't a malfunction, it's the expected, correct
    /// state for an ordinary, unprivileged invocation, which should still
    /// run (just enumerating only what the real, unprivileged uid can see
    /// -- exactly as it always did before this mechanism existed) rather
    /// than refuse to work at all. Any *other* failure (a different errno
    /// -- there's no ordinary reason `seteuid(0)` should fail any other
    /// way here) is a real error, returned as such, never silently
    /// swallowed the same way. A caller holding `Ok(guard)` either way can
    /// still trust euid is genuinely 0, for as long as `guard` stays
    /// alive, exactly when `guard` actually holds a real uid to restore.
    pub fn acquire() -> RestrictedResult<Self> {
        let real_uid = unsafe { libc::getuid() };
        // Safety: `seteuid` takes a plain `uid_t` value, no further
        // preconditions.
        if unsafe { libc::seteuid(0) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EPERM) {
                return Ok(TemporaryRoot { real_uid: None });
            }
            return io_error(format!("failed to re-elevate euid to root: {}", err));
        }
        Ok(TemporaryRoot {
            real_uid: Some(real_uid),
        })
    }
}

impl Drop for TemporaryRoot {
    fn drop(&mut self) {
        let Some(real_uid) = self.real_uid else {
            return;
        };
        // Safety: same contract as in `acquire` above.
        if unsafe { libc::seteuid(real_uid) } != 0 {
            // `Drop::drop` can't return a `Result`, and there is no
            // meaningful recovery from this: this process would otherwise
            // keep running at full root privilege for the rest of its
            // life, with nothing downstream aware that was ever supposed
            // to have been dropped. Continuing to run in that state is
            // categorically worse than aborting outright -- the same
            // "a false success is worse than a loud failure" reasoning
            // applied everywhere else privilege is involved in this
            // project.
            eprintln!(
                "FATAL: failed to drop euid back to {} after a temporary root \
                 elevation: {} -- aborting rather than continue running \
                 unexpectedly privileged",
                real_uid,
                std::io::Error::last_os_error()
            );
            std::process::abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_target_never_raises_above_an_already_tighter_current_hard_limit() {
        // The current hard limit (1024) is already tighter than what's being
        // asked for (a much larger soft/hard pair) -- the result must stay
        // at the tighter, already-in-force value, never grow.
        let (soft, hard) = clamp_target((1024, 1024), (1024 * 1024, 1024 * 1024));
        assert_eq!(hard, 1024);
        assert_eq!(soft, 1024);
    }

    #[test]
    fn clamp_target_accepts_a_desired_limit_below_the_current_hard_limit() {
        // An ordinary hardening pass: the current hard limit is generous
        // (e.g. inherited, effectively unbounded in practice), and the
        // desired target is genuinely lower -- the result should be exactly
        // the desired pair, unmodified.
        let (soft, hard) = clamp_target((u64::MAX, u64::MAX), (128, 128));
        assert_eq!(soft, 128);
        assert_eq!(hard, 128);
    }

    #[test]
    fn clamp_target_treats_rlim_infinity_as_no_ceiling_at_all() {
        // `RLIM_INFINITY` is a real sentinel (all bits set on this platform's
        // `rlim_t`), not just "a very large number" -- `clamp_target` must
        // special-case it explicitly (an `.min()` against it would otherwise
        // happen to work numerically too, but relying on that would be an
        // accident of `RLIM_INFINITY`'s specific bit pattern, not a
        // documented guarantee). Both current soft and hard are "infinity"
        // here -- i.e. no current ceiling on either -- specifically so this
        // test exercises only the hard-limit "no ceiling" handling, not the
        // separate current-soft-limit floor `clamp_target_never_raises_an_
        // inherited_lower_soft_limit` below covers.
        let (soft, hard) = clamp_target((libc::RLIM_INFINITY, libc::RLIM_INFINITY), (64, 64));
        assert_eq!(soft, 64);
        assert_eq!(hard, 64);
    }

    #[test]
    fn clamp_target_never_lets_the_soft_limit_exceed_the_resulting_hard_limit() {
        // A caller asking for soft > hard (shouldn't happen with this
        // module's own constants, all of which pass soft == hard, but the
        // function's own contract doesn't assume that) must still come out
        // with soft <= hard.
        let (soft, hard) = clamp_target((u64::MAX, u64::MAX), (500, 100));
        assert_eq!(hard, 100);
        assert_eq!(soft, 100);
    }

    #[test]
    fn clamp_target_never_raises_an_inherited_lower_soft_limit() {
        // A real review found this function could actually RAISE a soft
        // limit the caller had deliberately set lower than this module's own
        // target -- e.g. a caller that already soft-limited `RLIMIT_FSIZE`
        // to 1 MiB, with this module's own target at 256 MiB, previously got
        // that soft limit raised to 256 MiB: exactly backwards from the
        // entire point of this module, which is to only ever shrink limits,
        // never grow them. The current hard limit is "infinity" here (no
        // ceiling from that side) specifically so the only thing constraining
        // the result is the inherited soft limit itself, isolating the
        // regression this test guards against.
        let one_mib = 1024 * 1024;
        let two_fifty_six_mib = 256 * 1024 * 1024;
        let (soft, hard) = clamp_target(
            (one_mib, libc::RLIM_INFINITY),
            (two_fifty_six_mib, two_fifty_six_mib),
        );
        assert_eq!(
            soft, one_mib,
            "the caller's own, already-lower soft limit was raised instead of preserved"
        );
        assert_eq!(hard, two_fifty_six_mib);
    }

    /// `harden_resource_limits` genuinely mutates this *process's* own real,
    /// kernel-level resource limits -- there is no way to confirm it does
    /// what it claims without actually calling `setrlimit(2)` and reading
    /// the result back. Doing that directly from an ordinary `#[test]` was
    /// tried first, and it's actively dangerous: `cargo test` runs every
    /// `#[test]` in one shared process, so lowering `RLIMIT_NOFILE`/
    /// `RLIMIT_NPROC` process-wide from inside this test silently starves
    /// whatever any *other*, unrelated test elsewhere in this same binary
    /// needed -- confirmed directly during this module's own development,
    /// where exactly that intermittently broke
    /// `util::highlight::tests::executable_file_used_as_command_is_still_a_command`
    /// (a test that has nothing to do with this module) whenever the two
    /// happened to run in the same `cargo test` process. Once lowered,
    /// a real rlimit never goes back up for the rest of that process's life,
    /// so there's no way to "undo" the damage afterward either.
    ///
    /// The fix: run the real call, and every assertion about its effect, in
    /// a genuinely separate child *process* instead -- this test's own
    /// executable, re-invoked via `std::process::Command` with libtest's own
    /// `--exact <this test's name>` so only this one test runs there, plus
    /// an env var this test checks for on entry. On the first (outer, "am I
    /// the parent?") invocation that var is unset, so this spawns the child
    /// and asserts on its exit status; on the recursive (inner, "I am the
    /// child") invocation the var is set, so instead of behaving like an
    /// ordinary test this calls the real `harden_resource_limits`, checks
    /// every limit via a real `getrlimit(2)` readback, and calls
    /// `std::process::exit` directly with the verdict -- never returning
    /// into libtest's own pass/fail reporting for that recursive run at all,
    /// and, crucially, never touching any other test's shared process.
    /// Sentinel line `run_as_isolated_child` prints to stdout right before
    /// exiting 0, and the outer, parent-side half of this test greps for in
    /// addition to checking the child's exit status.
    ///
    /// This closes a real gap a review found in an earlier revision: the
    /// parent only asserted `output.status.success()`, having spawned the
    /// child via `--exact <a hardcoded test-name string>`. If that hardcoded
    /// name ever stopped matching any real test (e.g. after a rename, or a
    /// typo), libtest's own response to `--exact <nothing matches>` is to
    /// print "running 0 tests ... ok" and exit *successfully* -- so the
    /// parent's exit-status-only check would keep passing even though the
    /// real check inside `run_as_isolated_child` never ran at all. A plain
    /// exit-status comparison can't tell "ran and passed" apart from "ran
    /// nothing and that's considered a pass" by itself; this sentinel can,
    /// since it's only ever printed from inside a real, executed run of
    /// `run_as_isolated_child`, never by libtest's own harness output for a
    /// zero-tests-matched run.
    const CHILD_RAN_SENTINEL: &str = "CRUSH_LANG_HARDEN_TEST_CHILD_ACTUALLY_RAN";

    #[test]
    fn harden_resource_limits_actually_lowers_every_limit_it_claims_to() {
        const CHILD_ENV_VAR: &str = "CRUSH_LANG_HARDEN_TEST_IS_CHILD";
        // Built from `module_path!()` plus this test's own function name,
        // rather than a fully hand-typed literal, so the name passed to
        // `--exact` can't silently drift out of sync with this test's real
        // location if either is ever renamed -- one of the two things a
        // real review flagged about this test's old, fully-hand-typed name
        // (the other, the sentinel below, covers the case where the name
        // drifts anyway, e.g. because this constant itself wasn't updated).
        // `module_path!()` includes this crate's own name as its first
        // segment (e.g. `crush_lang::native_hardening::tests`), which
        // libtest's own test identifiers (and therefore `--exact`) don't --
        // confirmed directly (`cargo test -p crush-lang --lib -- --list`
        // shows this test as `native_hardening::tests::...`, with no
        // `crush_lang::` prefix) -- so that leading segment is stripped here
        // before use.
        let module_path_without_crate_name = module_path!()
            .split_once("::")
            .map(|(_crate_name, rest)| rest)
            .unwrap_or(module_path!());
        let test_name = format!(
            "{}::harden_resource_limits_actually_lowers_every_limit_it_claims_to",
            module_path_without_crate_name
        );

        if std::env::var_os(CHILD_ENV_VAR).is_some() {
            // `run_as_isolated_child`'s own return type is `!`: it always exits the
            // process itself, on success or failure, and control never returns here.
            run_as_isolated_child();
        }

        let exe = std::env::current_exe().expect("current_exe");
        let output = std::process::Command::new(exe)
            .args(["--exact", &test_name, "--nocapture"])
            .env(CHILD_ENV_VAR, "1")
            .output()
            .expect("failed to spawn isolated child process for rlimit test");

        assert!(
            output.status.success(),
            "isolated child process failed (status {:?}):\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(CHILD_RAN_SENTINEL),
            "isolated child process exited 0 but never printed its own \
             completion sentinel -- this is exactly the failure mode a real \
             review found: `--exact {:?}` matching zero tests (e.g. after a \
             rename) also exits 0 (libtest prints \"running 0 tests ... ok\"), \
             which an exit-status-only check can't tell apart from the real \
             check actually having run. stdout was: {}",
            test_name,
            stdout
        );
    }

    /// Reads back `(soft, hard)` for `$resource` via a direct `getrlimit(2)`
    /// call, for `run_as_isolated_child`'s own use -- it never uses the
    /// ordinary `assert!`/panic machinery (see that function's own doc
    /// comment for why), so a plain tuple expression is what it actually
    /// needs here.
    ///
    /// A macro, not a function, for the same reason `try_lower!` above is:
    /// `$resource`'s type is never written out by hand, so it can't drift
    /// out of sync with whatever `libc::getrlimit` actually requires on the
    /// platform being compiled for.
    macro_rules! current_rlimit {
        ($resource:expr) => {{
            let mut current = MaybeUninit::<libc::rlimit>::uninit();
            let res = unsafe { libc::getrlimit($resource, current.as_mut_ptr()) };
            if res != 0 {
                eprintln!("getrlimit failed: {}", std::io::Error::last_os_error());
                std::process::exit(1);
            }
            let current = unsafe { current.assume_init() };
            (current.rlim_cur, current.rlim_max)
        }};
    }

    /// The real body of `harden_resource_limits_actually_lowers_every_limit_it_claims_to`,
    /// run only inside the isolated child process that test spawns -- see
    /// its own doc comment. Deliberately avoids `assert!`/panic for its
    /// checks (a panic inside a libtest-run test, even one about to exit
    /// anyway, prints its own noisy default panic hook output to stderr,
    /// which the parent test would then have to filter out of a failure
    /// message that's supposed to be about rlimits, not about panic
    /// formatting): every check instead prints a plain diagnostic and calls
    /// `std::process::exit(1)` directly on failure, or `exit(0)` once every
    /// check has passed.
    fn run_as_isolated_child() -> ! {
        let result = harden_resource_limits();

        macro_rules! check {
            ($cond:expr, $($arg:tt)*) => {
                if !($cond) {
                    eprintln!($($arg)*);
                    std::process::exit(1);
                }
            };
        }

        let (soft, hard) = current_rlimit!(libc::RLIMIT_CORE);
        check!(soft == 0 && hard == 0, "RLIMIT_CORE not zeroed: ({}, {})", soft, hard);

        let (soft, hard) = current_rlimit!(libc::RLIMIT_NOFILE);
        check!(
            soft <= MAX_OPEN_FILES && hard <= MAX_OPEN_FILES,
            "RLIMIT_NOFILE not lowered: ({}, {})",
            soft,
            hard
        );

        // Deliberately no `RLIMIT_NPROC` check here -- `harden_resource_limits`
        // no longer touches it at all, see the doc comment above
        // `MAX_OPEN_FILES`'s own declaration for why.

        let (soft, hard) = current_rlimit!(libc::RLIMIT_FSIZE);
        check!(
            soft <= MAX_FILE_SIZE_BYTES && hard <= MAX_FILE_SIZE_BYTES,
            "RLIMIT_FSIZE not lowered: ({}, {})",
            soft,
            hard
        );

        let (soft, hard) = current_rlimit!(libc::RLIMIT_MEMLOCK);
        check!(soft == 0 && hard == 0, "RLIMIT_MEMLOCK not zeroed: ({}, {})", soft, hard);

        // `RLIMIT_AS` is platform-dependent, but no longer "attempted and
        // sometimes fails" -- `harden_resource_limits` now skips attempting
        // it on macOS entirely (see `MAX_ADDRESS_SPACE_BYTES`'s own doc
        // comment for why), so the expectation here is simply "untouched on
        // macOS, actually lowered everywhere else" -- not a special-cased
        // failure to tolerate.
        let (as_soft, as_hard) = current_rlimit!(libc::RLIMIT_AS);
        let as_actually_lowered =
            as_soft <= MAX_ADDRESS_SPACE_BYTES && as_hard <= MAX_ADDRESS_SPACE_BYTES;
        #[cfg(target_os = "macos")]
        check!(
            !as_actually_lowered,
            "RLIMIT_AS was supposedly skipped entirely on macOS, but was lowered anyway: \
             ({}, {})",
            as_soft,
            as_hard
        );
        #[cfg(not(target_os = "macos"))]
        check!(
            as_actually_lowered,
            "RLIMIT_AS not lowered on a platform expected to enforce it: ({}, {})",
            as_soft,
            as_hard
        );

        // With `RLIMIT_NPROC` removed and `RLIMIT_AS` no longer attempted (as
        // opposed to attempted-and-tolerated-if-it-fails) on macOS, nothing
        // this function does is expected to fail on any platform this
        // project supports -- so, unlike the old `RLIMIT_AS`-tolerant
        // version of this check, the aggregate result itself must simply be
        // `Ok`.
        check!(
            result.is_ok(),
            "harden_resource_limits returned an unexpected failure: {}",
            result.as_ref().err().map(|e| e.message()).unwrap_or_default()
        );

        println!("{}", CHILD_RAN_SENTINEL);
        std::process::exit(0)
    }

    #[test]
    fn ranges_to_close_splits_around_kept_fds() {
        assert_eq!(ranges_to_close(&[]), (vec![], 3));
        assert_eq!(ranges_to_close(&[7, 5]), (vec![(3, 4), (6, 6)], 8));
        // Stdio/negative entries are ignored, duplicates collapse, and a kept
        // fd right at 3 leaves no gap below it.
        assert_eq!(ranges_to_close(&[3, 3, 0, -1, 2, 4]), (vec![], 5));
        assert_eq!(ranges_to_close(&[501]), (vec![(3, 500)], 502));
    }

    /// `harden_process_environment` genuinely mutates this *process's* own
    /// environment, working directory, and open file descriptors -- the
    /// same "never run for real in the shared `cargo test` process" concern
    /// `harden_resource_limits_actually_lowers_every_limit_it_claims_to`'s
    /// own doc comment explains, and the same isolated-child-process fix:
    /// every assertion about the real effect runs in a freshly spawned
    /// child that exits directly, via its own sentinel-printing
    /// `run_as_isolated_environment_hardening_child`, never returning into
    /// libtest's shared-process test runner.
    const ENV_CHILD_RAN_SENTINEL: &str = "CRUSH_LANG_HARDEN_ENV_TEST_CHILD_ACTUALLY_RAN";

    #[test]
    fn harden_process_environment_clears_env_chdir_and_closes_extra_fds() {
        const CHILD_ENV_VAR: &str = "CRUSH_LANG_HARDEN_ENV_TEST_IS_CHILD";
        const CANARY_ENV_VAR: &str = "CRUSH_LANG_HARDEN_ENV_TEST_CANARY";

        let module_path_without_crate_name = module_path!()
            .split_once("::")
            .map(|(_crate_name, rest)| rest)
            .unwrap_or(module_path!());
        let test_name = format!(
            "{}::harden_process_environment_clears_env_chdir_and_closes_extra_fds",
            module_path_without_crate_name
        );

        if std::env::var_os(CHILD_ENV_VAR).is_some() {
            run_as_isolated_environment_hardening_child();
        }

        let exe = std::env::current_exe().expect("current_exe");
        let output = std::process::Command::new(exe)
            .args(["--exact", &test_name, "--nocapture"])
            .env(CHILD_ENV_VAR, "1")
            // The variable `harden_process_environment` is expected to
            // remove -- checked for absence inside the child, after it runs.
            .env(CANARY_ENV_VAR, "present")
            .output()
            .expect("failed to spawn isolated child process for environment-hardening test");

        assert!(
            output.status.success(),
            "isolated child process failed (status {:?}):\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(ENV_CHILD_RAN_SENTINEL),
            "isolated child process exited 0 but never printed its own completion \
             sentinel -- see harden_resource_limits_actually_lowers_every_limit_it_claims_to's \
             own doc comment for exactly why an exit-status-only check can't be trusted here. \
             stdout was: {}",
            stdout
        );
    }

    /// The real body of `harden_process_environment_clears_env_chdir_and_closes_extra_fds`,
    /// run only inside the isolated child process that test spawns. Same
    /// avoid-`assert!`/panic discipline as `run_as_isolated_child` above,
    /// for the same reason.
    fn run_as_isolated_environment_hardening_child() -> ! {
        const CANARY_ENV_VAR: &str = "CRUSH_LANG_HARDEN_ENV_TEST_CANARY";

        macro_rules! check {
            ($cond:expr, $($arg:tt)*) => {
                if !($cond) {
                    eprintln!($($arg)*);
                    std::process::exit(1);
                }
            };
        }

        check!(
            std::env::var_os(CANARY_ENV_VAR).is_some(),
            "test setup itself is broken: the canary env var isn't even set before \
             hardening ran"
        );

        // Opened before hardening runs, specifically to have a real, extra
        // fd (beyond 0/1/2) to confirm gets closed -- `/dev/null` always
        // exists and is always openable, with no side effect worth
        // avoiding.
        let extra_file = std::fs::File::open("/dev/null")
            .unwrap_or_else(|e| { eprintln!("could not open /dev/null: {}", e); std::process::exit(1); });
        let extra_fd = {
            use std::os::fd::AsRawFd;
            extra_file.as_raw_fd()
        };
        check!(extra_fd >= 3, "expected a real fd >= 3, got {}", extra_fd);

        let hardened = harden_process_environment(&[]);
        check!(
            hardened.is_ok(),
            "harden_process_environment failed: {}",
            hardened.as_ref().err().map(|e| e.message()).unwrap_or_default()
        );

        check!(
            std::env::var_os(CANARY_ENV_VAR).is_none(),
            "canary env var was still present after harden_process_environment"
        );
        check!(
            std::env::vars_os().next().is_none(),
            "environment was not fully cleared -- at least one variable remains: {:?}",
            std::env::vars_os().next()
        );

        let cwd = std::env::current_dir().unwrap_or_else(|e| { eprintln!("current_dir failed: {}", e); std::process::exit(1); });
        check!(cwd == std::path::Path::new("/"), "cwd was not changed to / -- got {:?}", cwd);

        // `fcntl(fd, F_GETFD)` fails with EBADF once a descriptor is
        // actually closed -- the direct way to confirm `extra_fd`, closed
        // by `close_inherited_fds` above, is genuinely gone rather than
        // merely no longer referenced by `extra_file` (whose own `Drop`
        // never ran -- `extra_file` is still alive here, deliberately not
        // dropped, so this is checking `harden_process_environment`'s own
        // effect, not an ordinary Rust-side close on scope exit).
        let fcntl_result = unsafe { libc::fcntl(extra_fd, libc::F_GETFD) };
        check!(
            fcntl_result == -1,
            "extra fd {} was still open after harden_process_environment (fcntl returned {})",
            extra_fd,
            fcntl_result
        );
        std::mem::forget(extra_file); // Avoid a double-close on drop; the fd is already gone.

        for fd in [0, 1, 2] {
            let fcntl_result = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            check!(
                fcntl_result != -1,
                "stdio fd {} was unexpectedly closed by harden_process_environment",
                fd
            );
        }

        println!("{}", ENV_CHILD_RAN_SENTINEL);
        std::process::exit(0)
    }

    /// Sentinel for `close_inherited_fds_closes_every_fd_regardless_of_number_or_rlimit`'s
    /// isolated child -- same reason as `CHILD_RAN_SENTINEL` above.
    const FD_CLOSE_CHILD_RAN_SENTINEL: &str = "CRUSH_RESTRICTED_FD_CLOSE_TEST_CHILD_ACTUALLY_RAN";

    /// Regression test for a real, live-verified security finding: the old
    /// `close_inherited_fds` only walked `3..min(RLIMIT_NOFILE soft, 65536)`,
    /// so any inherited fd numbered at or above a (possibly attacker-lowered,
    /// or `harden_resource_limits`-lowered) `RLIMIT_NOFILE` -- or simply at or
    /// above 65536 -- survived into the setuid process untouched.
    ///
    /// Runs in an isolated child process (same pattern, and same reason, as
    /// `harden_resource_limits_actually_lowers_every_limit_it_claims_to`):
    /// closing every fd and permanently lowering `RLIMIT_NOFILE` would wreck
    /// the shared `cargo test` process.
    #[test]
    fn close_inherited_fds_closes_every_fd_regardless_of_number_or_rlimit() {
        run_fd_close_test_in_child(
            "close_inherited_fds_closes_every_fd_regardless_of_number_or_rlimit",
            false,
        );
    }

    /// Same check, but forcing Linux's `/proc/self/fd` fallback (used when
    /// `close_range` is unavailable) instead of `close_range` itself.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_proc_self_fd_fallback_closes_every_fd_regardless_of_number_or_rlimit() {
        run_fd_close_test_in_child(
            "linux_proc_self_fd_fallback_closes_every_fd_regardless_of_number_or_rlimit",
            true,
        );
    }

    /// Set (non-empty) in the child to make it call the Linux
    /// `/proc/self/fd` fallback directly instead of `close_inherited_fds`.
    const FD_CLOSE_USE_PROC_FALLBACK_ENV_VAR: &str = "CRUSH_RESTRICTED_FD_CLOSE_TEST_USE_PROC_FALLBACK";

    fn run_fd_close_test_in_child(test_fn_name: &str, use_proc_fallback: bool) {
        const CHILD_ENV_VAR: &str = "CRUSH_RESTRICTED_FD_CLOSE_TEST_IS_CHILD";
        let module_path_without_crate_name = module_path!()
            .split_once("::")
            .map(|(_crate_name, rest)| rest)
            .unwrap_or(module_path!());
        let test_name = format!("{}::{}", module_path_without_crate_name, test_fn_name);

        if std::env::var_os(CHILD_ENV_VAR).is_some() {
            run_as_isolated_fd_close_child();
        }

        let exe = std::env::current_exe().expect("current_exe");
        let output = std::process::Command::new(exe)
            .args(["--exact", &test_name, "--nocapture"])
            .env(CHILD_ENV_VAR, "1")
            .env(FD_CLOSE_USE_PROC_FALLBACK_ENV_VAR, if use_proc_fallback { "1" } else { "" })
            .output()
            .expect("failed to spawn isolated child process for fd-closing test");

        assert!(
            output.status.success(),
            "isolated child process failed (status {:?}):\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(FD_CLOSE_CHILD_RAN_SENTINEL),
            "isolated child exited 0 without printing its sentinel; stdout was: {}",
            stdout
        );
    }

    fn run_as_isolated_fd_close_child() -> ! {
        macro_rules! check {
            ($cond:expr, $($arg:tt)*) => {
                if !($cond) {
                    eprintln!($($arg)*);
                    std::process::exit(1);
                }
            };
        }

        // Raise the soft limit as high as this platform allows (up to a bit
        // past 65536), so the test can plant an fd above the old
        // implementation's hard-coded 65536 scan cap where possible.
        let (_, hard) = current_rlimit!(libc::RLIMIT_NOFILE);
        let mut raised_soft: libc::rlim_t = 0;
        for candidate in [70_000 as libc::rlim_t, 10_240, 4_096, 1_024] {
            let candidate = if hard == libc::RLIM_INFINITY { candidate } else { candidate.min(hard) };
            let lim = libc::rlimit { rlim_cur: candidate, rlim_max: hard };
            if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) } == 0 {
                raised_soft = candidate;
                break;
            }
        }
        check!(raised_soft >= 1_024, "could not raise RLIMIT_NOFILE soft limit to at least 1024");

        let devnull = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
        check!(devnull >= 3, "open(/dev/null) failed or returned a stdio fd: {}", devnull);

        // 500/502 must be closed; 501 is listed in `keep_fds` and must
        // survive (exercising the "close the gaps around a kept fd" path
        // native-ping relies on). 65_600 (when the platform let us raise the
        // limit that far) is above the old implementation's 65536 cap.
        let mut to_close: Vec<libc::c_int> = vec![devnull, 500, 502, 1_000];
        if raised_soft > 65_600 {
            to_close.push(65_600);
        } else {
            println!("note: RLIMIT_NOFILE could only be raised to {}, skipping the >65536 fd", raised_soft);
        }
        let kept: libc::c_int = 501;
        for &fd in to_close.iter().chain(std::iter::once(&kept)) {
            if fd == devnull {
                continue;
            }
            let res = unsafe { libc::dup2(devnull, fd) };
            check!(res == fd, "dup2(devnull, {}) failed: {}", fd, std::io::Error::last_os_error());
        }

        // Now lower RLIMIT_NOFILE far below every planted fd -- exactly what
        // `harden_resource_limits` itself does (to `MAX_OPEN_FILES`) before
        // `harden_process_environment` runs, and what an attacker invoking
        // the setuid binary directly can do too.
        let low = libc::rlimit { rlim_cur: MAX_OPEN_FILES, rlim_max: MAX_OPEN_FILES };
        check!(
            unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &low) } == 0,
            "could not lower RLIMIT_NOFILE: {}",
            std::io::Error::last_os_error()
        );

        let use_proc_fallback = std::env::var_os(FD_CLOSE_USE_PROC_FALLBACK_ENV_VAR).is_some_and(|v| !v.is_empty());
        #[cfg(target_os = "linux")]
        let closed = if use_proc_fallback {
            linux_fds::close_via_proc_self_fd(&[kept])
        } else {
            close_inherited_fds(&[kept])
        };
        #[cfg(not(target_os = "linux"))]
        let closed = {
            check!(!use_proc_fallback, "the /proc/self/fd fallback only exists on Linux");
            close_inherited_fds(&[kept])
        };
        check!(
            closed.is_ok(),
            "close_inherited_fds returned an error: {}",
            closed.as_ref().err().map(|e| e.message()).unwrap_or_default()
        );

        for &fd in &to_close {
            let res = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            let errno = std::io::Error::last_os_error().raw_os_error();
            check!(
                res == -1 && errno == Some(libc::EBADF),
                "fd {} survived close_inherited_fds (fcntl returned {}, errno {:?})",
                fd,
                res,
                errno
            );
        }
        check!(
            unsafe { libc::fcntl(kept, libc::F_GETFD) } != -1,
            "fd {} was listed in keep_fds but was closed anyway",
            kept
        );
        for fd in [0, 1, 2] {
            check!(unsafe { libc::fcntl(fd, libc::F_GETFD) } != -1, "stdio fd {} was closed", fd);
        }

        println!("{}", FD_CLOSE_CHILD_RAN_SENTINEL);
        std::process::exit(0)
    }

    /// `drop_to_real_identity_temporarily`'s own happy path -- genuinely dropping
    /// supplementary groups/egid/euid -- can only be exercised for real by
    /// a process that started out privileged (root), which, same as every
    /// other setuid-dependent check in this codebase (see e.g.
    /// `native_exec.rs`'s own tests), a `cargo test` process never is; the
    /// real end-to-end proof lives in a container-based manual
    /// verification instead (see `docs/superpowers/plans/
    /// top-level-install-script-report.md`'s own setuid-validation
    /// precedent). What *is* testable here, directly, in this shared
    /// process: called from an ordinary, unprivileged, non-setuid test
    /// process (exactly the state every `cargo test` run is already in,
    /// and exactly the common, non-setuid-install case for a real native
    /// command), this must be a harmless, successful no-op -- not an
    /// error -- confirmed via `drop_to_real_identity_temporarily`'s own early
    /// `geteuid() != 0` check, which this exercises directly (this test
    /// process is never root, so that check's own `false` branch is what
    /// runs here). A real review initially had this return `Err` in
    /// exactly this case, which broke every ordinary, non-setuid
    /// `$host.procs` invocation outright (`setgroups` requires privilege
    /// to call at all, regardless of direction) -- reproduced directly
    /// against a real, non-setuid install before this fix. Never reaching
    /// `setgroups`/`setegid`/`seteuid` at all also means nothing about
    /// this test process's own real identity is touched -- safe to call
    /// directly here, unlike `harden_resource_limits`, which genuinely
    /// succeeds even when unprivileged and so needs the isolated-child
    /// treatment.
    #[test]
    fn drop_to_real_identity_temporarily_is_a_harmless_no_op_when_called_unprivileged() {
        assert!(drop_to_real_identity_temporarily().is_ok());
    }

    /// The permanent drop, called from an ordinary unprivileged process
    /// (real == effective == saved), must also succeed and change nothing:
    /// its `seteuid(0)` re-elevation attempt gets `EPERM` (treated as "nothing
    /// to drop"), the set calls set each id to the value it already has, and
    /// the verification, including the `seteuid(0)`-must-fail probe, passes.
    /// Safe to run in the shared test process because none of that changes
    /// this process's identity.
    #[test]
    fn drop_to_real_identity_permanently_is_a_harmless_no_op_when_called_unprivileged() {
        let before = unsafe { (libc::getuid(), libc::geteuid(), libc::getgid(), libc::getegid()) };
        if before.1 == 0 {
            // Running the test suite as root: this would really drop root
            // for the shared test process. The isolated-child test below
            // covers that case instead.
            return;
        }
        let result = drop_to_real_identity_permanently();
        assert!(result.is_ok(), "{}", result.err().map(|e| e.message()).unwrap_or_default());
        let after = unsafe { (libc::getuid(), libc::geteuid(), libc::getgid(), libc::getegid()) };
        assert_eq!(before, after);
    }

    #[cfg(target_os = "linux")]
    const PRIV_DROP_CHILD_RAN_SENTINEL: &str = "CRUSH_RESTRICTED_PRIV_DROP_TEST_CHILD_ACTUALLY_RAN";

    /// End-to-end check of the two-step drop against a real setuid-root
    /// identity, Linux only. It can only run when the test binary itself runs
    /// as root (e.g. inside the `crush-setuid-validation` container); as an
    /// ordinary user the child prints a note and passes without checking
    /// anything.
    ///
    /// As root, the isolated child first *recreates the exact identity a
    /// setuid-root binary has when an unprivileged user runs it*:
    /// `setresgid(n, n, n)` then `setresuid(n, 0, 0)` for `n = 65534`
    /// (`nobody`), with a non-empty supplementary group list. Then it checks:
    /// 1. after `drop_to_real_identity_temporarily`: uid `(n, n, 0)` -- saved
    ///    still 0 -- and supplementary groups cleared;
    /// 2. `TemporaryRoot::acquire` really re-elevates (euid 0), and dropping
    ///    the guard returns euid to `n`;
    /// 3. after `drop_to_real_identity_permanently`: uid and gid are
    ///    `(n, n, n)`, `seteuid(0)`/`setuid(0)` fail with `EPERM`, and
    ///    `TemporaryRoot::acquire` is now a no-op.
    #[cfg(target_os = "linux")]
    #[test]
    fn two_step_privilege_drop_against_a_real_setuid_root_identity() {
        const CHILD_ENV_VAR: &str = "CRUSH_RESTRICTED_PRIV_DROP_TEST_IS_CHILD";
        let module_path_without_crate_name = module_path!()
            .split_once("::")
            .map(|(_crate_name, rest)| rest)
            .unwrap_or(module_path!());
        let test_name = format!(
            "{}::two_step_privilege_drop_against_a_real_setuid_root_identity",
            module_path_without_crate_name
        );

        if std::env::var_os(CHILD_ENV_VAR).is_some() {
            run_as_isolated_priv_drop_child();
        }

        let exe = std::env::current_exe().expect("current_exe");
        let output = std::process::Command::new(exe)
            .args(["--exact", &test_name, "--nocapture"])
            .env(CHILD_ENV_VAR, "1")
            .output()
            .expect("failed to spawn isolated child process for privilege-drop test");
        assert!(
            output.status.success(),
            "isolated child process failed (status {:?}):\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(PRIV_DROP_CHILD_RAN_SENTINEL),
            "isolated child exited 0 without printing its sentinel; stdout was: {}",
            stdout
        );
    }

    #[cfg(target_os = "linux")]
    fn run_as_isolated_priv_drop_child() -> ! {
        macro_rules! check {
            ($cond:expr, $($arg:tt)*) => {
                if !($cond) {
                    eprintln!($($arg)*);
                    std::process::exit(1);
                }
            };
        }
        fn resuid() -> (libc::uid_t, libc::uid_t, libc::uid_t) {
            let (mut r, mut e, mut s) = (0, 0, 0);
            unsafe { libc::getresuid(&mut r, &mut e, &mut s) };
            (r, e, s)
        }
        fn resgid() -> (libc::gid_t, libc::gid_t, libc::gid_t) {
            let (mut r, mut e, mut s) = (0, 0, 0);
            unsafe { libc::getresgid(&mut r, &mut e, &mut s) };
            (r, e, s)
        }
        fn ngroups() -> libc::c_int {
            unsafe { libc::getgroups(0, std::ptr::null_mut()) }
        }

        if unsafe { libc::geteuid() } != 0 {
            println!("note: not running as root, so the real setuid-root identity can't be recreated; skipped");
            println!("{}", PRIV_DROP_CHILD_RAN_SENTINEL);
            std::process::exit(0);
        }

        const N: libc::uid_t = 65534;
        let groups: [libc::gid_t; 2] = [0, 4];
        check!(unsafe { libc::setgroups(2, groups.as_ptr()) } == 0, "setup: setgroups failed");
        check!(unsafe { libc::setresgid(N, N, N) } == 0, "setup: setresgid failed");
        check!(unsafe { libc::setresuid(N, 0, 0) } == 0, "setup: setresuid failed");
        check!(resuid() == (N, 0, 0), "setup: unexpected uids {:?}", resuid());
        check!(ngroups() == 2, "setup: expected 2 supplementary groups, got {}", ngroups());
        println!("setup (setuid-root as nobody): uid {:?} gid {:?} groups {}", resuid(), resgid(), ngroups());

        let r = drop_to_real_identity_temporarily();
        check!(r.is_ok(), "temporary drop failed: {}", r.err().map(|e| e.message()).unwrap_or_default());
        println!("after temporary drop: uid {:?} gid {:?} groups {}", resuid(), resgid(), ngroups());
        check!(resuid() == (N, N, 0), "after temporary drop: expected uid (n, n, 0), got {:?}", resuid());
        check!(ngroups() == 0, "after temporary drop: supplementary groups not cleared ({})", ngroups());

        {
            let guard = TemporaryRoot::acquire();
            check!(guard.is_ok(), "TemporaryRoot::acquire failed");
            let guard = guard.unwrap();
            check!(guard.real_uid == Some(N), "TemporaryRoot did not re-elevate");
            check!(unsafe { libc::geteuid() } == 0, "TemporaryRoot held but euid != 0");
            println!("inside TemporaryRoot: uid {:?}", resuid());
        }
        check!(resuid() == (N, N, 0), "after TemporaryRoot dropped: expected (n, n, 0), got {:?}", resuid());

        let r = drop_to_real_identity_permanently();
        check!(r.is_ok(), "permanent drop failed: {}", r.err().map(|e| e.message()).unwrap_or_default());
        println!("after permanent drop: uid {:?} gid {:?} groups {}", resuid(), resgid(), ngroups());
        check!(resuid() == (N, N, N), "after permanent drop: expected uid (n, n, n), got {:?}", resuid());
        check!(resgid() == (N, N, N), "after permanent drop: expected gid (n, n, n), got {:?}", resgid());
        check!(ngroups() == 0, "after permanent drop: supplementary groups not empty ({})", ngroups());

        let seteuid_res = unsafe { libc::seteuid(0) };
        let seteuid_errno = std::io::Error::last_os_error().raw_os_error();
        check!(
            seteuid_res == -1 && seteuid_errno == Some(libc::EPERM),
            "seteuid(0) after permanent drop: returned {}, errno {:?}",
            seteuid_res,
            seteuid_errno
        );
        check!(unsafe { libc::setuid(0) } == -1, "setuid(0) succeeded after permanent drop");
        check!(unsafe { libc::setresuid(0, 0, 0) } == -1, "setresuid(0,0,0) succeeded after permanent drop");
        let guard = TemporaryRoot::acquire();
        check!(
            matches!(&guard, Ok(g) if g.real_uid.is_none()),
            "TemporaryRoot::acquire re-elevated after the permanent drop"
        );
        println!("after permanent drop: seteuid(0)/setuid(0)/setresuid(0,0,0) all refused with EPERM");

        println!("{}", PRIV_DROP_CHILD_RAN_SENTINEL);
        std::process::exit(0)
    }

    /// Same reasoning as `drop_to_real_identity_is_a_harmless_no_op_when_
    /// called_unprivileged` above, for the other half of this module's
    /// privilege handling: an ordinary, unprivileged, non-setuid test
    /// process's own saved-set-user-ID is just its own real uid, never 0,
    /// so `seteuid(0)` fails with `EPERM` here -- which `acquire` must
    /// treat as the expected, harmless "not actually setuid-capable" case
    /// (`Ok`, holding nothing to restore later), not an error. A real
    /// review initially had this return `Err` in exactly this case too,
    /// which would have made `native-procs`'s own row-producing thread
    /// panic on every ordinary, non-setuid invocation.
    #[test]
    fn temporary_root_acquire_is_a_harmless_no_op_when_called_unprivileged() {
        if unsafe { libc::geteuid() } == 0 {
            // Running the suite as root (e.g. in the setuid-validation
            // container): `seteuid(0)` trivially succeeds, so this test's
            // premise doesn't hold. `two_step_privilege_drop_against_a_real_
            // setuid_root_identity` covers the privileged case.
            return;
        }
        let guard = TemporaryRoot::acquire();
        assert!(guard.is_ok());
        assert!(guard.unwrap().real_uid.is_none());
    }
}
