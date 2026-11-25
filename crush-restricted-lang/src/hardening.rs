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

/// Upper bound on how many fds `close_inherited_fds` ever walks, independent
/// of whatever `RLIMIT_NOFILE` soft limit is actually in force -- mirrors
/// `native_exec.rs`'s own `MAX_FDS_TO_SCAN` (same reasoning: a hard cap
/// rather than trusting an arbitrarily high inherited limit to still make a
/// full scan cheap).
const MAX_FDS_TO_SCAN: libc::rlim_t = 65536;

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
/// Meant to be called as the very first line of a native command's own
/// `main()` -- before `harden_resource_limits`, before anything else at
/// all, including whatever setup a `run()`-style function the rest of
/// `main()` delegates to would otherwise do first. The concern isn't just
/// this process's own code reading a dangerous environment variable
/// directly: a dynamic library loaded via `dlopen` (whether by this
/// binary's own code or by some std/dependency internal triggered by
/// ordinary use, before this function ever gets a chance to run) is
/// itself subject to the *ordinary*, unsanitized environment-based search
/// path resolution (`$LD_LIBRARY_PATH` on Linux, `$DYLD_LIBRARY_PATH`/
/// `$DYLD_FRAMEWORK_PATH` on macOS) -- unlike the *initial* exec-time
/// dynamic linking into this process, which the OS's own loader already
/// sanitizes specially for a setuid/setgid-elevated process. So every
/// instruction that runs before this function does is one more chance for
/// something to `dlopen` a library while the inherited, attacker-supplied
/// environment is still in force; the only way to close that window
/// instead of merely narrowing it is to make this the actual first thing
/// that runs. This does mean the fd-closing scan below walks whatever
/// (possibly large) `RLIMIT_NOFILE` this process inherited, rather than
/// the smaller range `harden_resource_limits` would otherwise have
/// already clamped it to -- `MAX_FDS_TO_SCAN` bounds that cost regardless,
/// and a bounded loop of `close()` calls is cheap even at that size, so
/// this is a cost worth paying for closing the `dlopen` window for real.
///
/// No native command that exists today (`$host.procs`, the one real one)
/// has any legitimate need for a single environment variable, a specific
/// working directory, or any fd beyond its own stdin/stdout/stderr -- so
/// clearing all of it, rather than trying to enumerate and allowlist
/// whatever subset might plausibly be safe, is both the simplest and the
/// most conservative thing to do. This closes off a dependency this binary
/// links (now or in the future) accidentally consulting an
/// attacker-controlled environment variable it was never meant to
/// (`$PATH`-based lookups, locale/`$TZ`-driven formatting quirks, ...)
/// without this binary's own code ever having to audit every transitive
/// dependency for that possibility, and removes whatever an attacker
/// invoking this binary directly left open or set as a pure hygiene
/// measure, not because any specific exploit through them was found.
///
/// Every step here is best-effort, same as `harden_resource_limits`:
/// `chdir`/fd-closing failures are not reported at all (there is nothing
/// a caller could usefully do differently in response, and `chdir` to `/`
/// in particular should never actually fail on a sane system), and even a
/// failure removing a specific environment variable doesn't stop the rest
/// from being cleared. This function never returns an error for that
/// reason -- unlike `harden_resource_limits`, there is no meaningful
/// "some of this failed" case worth surfacing to the caller here.
/// `keep_fds` is almost always empty (`native-procs`/`native-threads` both
/// pass `&[]`): those two create no fd of their own before this runs, so
/// there's nothing to preserve. `native-ping` is the one caller that
/// passes its own raw ICMP socket's fd here -- that socket has to be
/// created *before* `drop_to_real_identity` (it's the one operation in
/// that whole binary that needs root at all), which means it already
/// exists, open, by the time this function's own fd-closing sweep below
/// would otherwise indiscriminately close it along with everything else
/// `>= 3`. Found directly: an earlier version of this function took no
/// such list at all, and `native-ping`'s own raw socket came back `EBADF`
/// the moment anything tried to use it, having been silently closed out
/// from under it by this exact sweep.
pub fn harden_process_environment(keep_fds: &[libc::c_int]) {
    // Safety: `std::env::remove_var` is unsafe only because it's unsound to
    // call concurrently with something else reading/writing the process
    // environment (another thread calling `std::env::var`/`vars`, or any C
    // library code reading `environ` directly) -- this function is meant to
    // run as the very first thing a native command's own `main()` does,
    // before any other thread has been spawned (the request-reading and
    // row-producing threads `native-procs` itself spawns, for example, both
    // start later), so there is nothing else in this process that could be
    // racing this loop.
    for (key, _) in std::env::vars_os() {
        unsafe {
            std::env::remove_var(key);
        }
    }

    let _ = std::env::set_current_dir("/");

    close_inherited_fds(keep_fds);
}

/// Closes every fd `>= 3` except those listed in `keep_fds`, up to (but not
/// including) whatever `RLIMIT_NOFILE` soft limit is currently in force
/// (capped by `MAX_FDS_TO_SCAN`) -- see `harden_process_environment`'s own
/// doc comment for why. `close()` on an fd that was never open is simply
/// ignored, same as `native_exec.rs`'s own `close_fds_except`.
fn close_inherited_fds(keep_fds: &[libc::c_int]) {
    let upper_bound = current_nofile_soft_limit().min(MAX_FDS_TO_SCAN);
    for fd in 3..(upper_bound as i32) {
        if keep_fds.contains(&fd) {
            continue;
        }
        unsafe {
            libc::close(fd);
        }
    }
}

/// The current `RLIMIT_NOFILE` soft limit, or `MAX_FDS_TO_SCAN` if it can't
/// be read at all (fails safe towards "scan a bounded range" rather than
/// "scan nothing").
fn current_nofile_soft_limit() -> libc::rlim_t {
    let mut current = MaybeUninit::<libc::rlimit>::uninit();
    // Safety: same contract as every other `getrlimit` call in this module.
    let res = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, current.as_mut_ptr()) };
    if res != 0 {
        return MAX_FDS_TO_SCAN;
    }
    // Safety: `getrlimit` returned success above.
    let current = unsafe { current.assume_init() };
    if current.rlim_cur == libc::RLIM_INFINITY {
        MAX_FDS_TO_SCAN
    } else {
        current.rlim_cur
    }
}

/// Drops this process's own supplementary group list, effective gid, and
/// effective uid down to its real gid/uid -- permanently, with no mechanism
/// to restore the supplementary groups afterward (unlike `TemporaryRoot`
/// below, which *can* re-elevate euid specifically, since that's the one
/// piece an operation like `sys.refresh_all()` actually needs back,
/// narrowly, later).
///
/// Meant to be called as the literal first thing a setuid-eligible native
/// command's own `main()` does -- before `harden_process_environment`,
/// before anything else at all. The reasoning is the same as
/// `harden_process_environment`'s own "as early as possible, not merely
/// early" argument: every instruction that runs before this one does so
/// carrying full root privilege (euid 0) for no reason beyond having
/// inherited it from the setuid exec, which is pure, avoidable risk for any
/// native command whose actual privileged work (if it has any at all) is
/// narrow and well-identified -- see `TemporaryRoot`. A native command that
/// was never installed setuid/setgid/capability-elevated in the first place
/// is unaffected either way: dropping to the real identity when effective
/// and real already match is a no-op.
///
/// Every step checks its own return value and fails loudly (returns `Err`,
/// never silently continues as if it had succeeded) on the first failure --
/// this is privilege-dropping code specifically, where "looks like it
/// worked but didn't" is categorically worse than refusing to run at all:
/// a caller that silently kept running at full privilege after a failed
/// drop would be worse off than this function not existing, since nothing
/// downstream would have any reason to suspect it. The order matters:
/// clearing supplementary groups (`setgroups`) requires privilege
/// (`CAP_SETGID`/root) to call *at all*, regardless of direction, so it has
/// to happen before dropping euid -- after that, there would be no way to
/// call it again, successfully, for the rest of this process's life.
pub fn drop_to_real_identity() -> RestrictedResult<()> {
    // Nothing to drop, and nothing privileged enough to even attempt it
    // with: `setgroups` requires root (or CAP_SETGID) to call *at all*,
    // regardless of direction, so an ordinary, non-setuid invocation --
    // the common case for a native command that was simply never
    // installed with any elevation at all -- would otherwise fail this
    // function outright on its very first step, for an operation that
    // wouldn't have changed anything anyway. Checked via a live
    // `geteuid()`, not an assumption: this is specifically "do I currently
    // hold root privilege via euid", the one thing `setgroups`/`setegid`/
    // `seteuid` below can actually act on -- a hypothetical future native
    // command elevated only via a Linux file capability (`setcap
    // cap_net_raw+ep`), not setuid, would also have `geteuid() != 0` here,
    // correctly skipping this function entirely: dropping a capability
    // needs a wholly different mechanism (`cap_set_proc`/`prctl`), out of
    // scope for this one.
    if unsafe { libc::geteuid() } != 0 {
        return Ok(());
    }

    let real_uid = unsafe { libc::getuid() };
    let real_gid = unsafe { libc::getgid() };

    // Safety: `setgroups(0, NULL)` is documented to clear the calling
    // process's own supplementary group list entirely when `ngroups` is 0 --
    // the pointer is never read in that case, so a null one is fine. The
    // `ngroups` parameter's own type differs across platforms (`c_int` on
    // BSD/macOS, `size_t` on Linux) -- `0` is written as a bare literal, not
    // hand-typed, so the compiler picks whichever type this platform's own
    // `libc::setgroups` declaration actually wants, the same reasoning
    // `try_lower!`'s own doc comment explains for `RLIMIT_*`.
    if unsafe { libc::setgroups(0, std::ptr::null()) } != 0 {
        return io_error(format!(
            "failed to clear supplementary groups: {}",
            std::io::Error::last_os_error()
        ));
    }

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

    Ok(())
}

/// RAII guard that re-elevates this process's own effective uid to root
/// (0) for as long as it's held, and unconditionally drops back to the
/// real uid captured at `acquire` time when dropped -- including when
/// dropped during a panic unwind, via `Drop`, so a panicking privileged
/// operation can never leave this process stuck running elevated for the
/// rest of its life. This is the counterpart to `drop_to_real_identity`
/// above: that function drops privilege permanently, with nothing kept
/// around to restore it; this one is for the narrow case where a specific,
/// later operation (e.g. `sys.refresh_all()`'s own OS-level process
/// enumeration, which needs root to see every user's process ownership,
/// not just the real uid's own) genuinely needs euid 0 back, briefly.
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
    fn current_nofile_soft_limit_never_returns_zero() {
        // Pure read-only (never calls `setrlimit`), so safe to call directly
        // in this shared test process -- every real system has at least a
        // few file descriptors available, so a genuine 0 would mean this
        // function's own fallback-on-failure path is broken, not a real
        // system state.
        assert!(current_nofile_soft_limit() > 0);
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

        harden_process_environment(&[]);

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

    /// `drop_to_real_identity`'s own happy path -- genuinely dropping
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
    /// error -- confirmed via `drop_to_real_identity`'s own early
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
    fn drop_to_real_identity_is_a_harmless_no_op_when_called_unprivileged() {
        assert!(drop_to_real_identity().is_ok());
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
        let guard = TemporaryRoot::acquire();
        assert!(guard.is_ok());
        assert!(guard.unwrap().real_uid.is_none());
    }
}
