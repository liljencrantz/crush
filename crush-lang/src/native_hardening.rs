//! Resource-limit self-hardening for native-command binaries.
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

use crate::errors::{CrushError, CrushResult, error};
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
/// in total -- confirmed by running it against a real, busy machine with over a
/// thousand live processes (see this crate's own tests and
/// `tests/host_procs_is_a_real_native_command.crush`) well under this limit.
/// 128 leaves comfortable headroom above that handful for the command's own
/// stdin/stdout/stderr, any shared libraries it has mapped, and a little slack
/// for a future native command with modestly heavier fd needs, while still
/// being a tiny fraction of a typical inherited soft limit (often in the tens
/// of thousands, sometimes unlimited).
pub const MAX_OPEN_FILES: libc::rlim_t = 128;

/// Maximum number of simultaneous processes (this binary's own child
/// processes, plus itself) a native command is allowed after hardening.
///
/// No native command that exists today forks at all. 16 is small enough to
/// make a fork-bomb-style exploit pointless, while still leaving room for a
/// future native command that legitimately spawns a small, bounded number of
/// helper processes.
pub const MAX_PROCESSES: libc::rlim_t = 16;

/// Maximum virtual address space (in bytes) a native command is allowed to
/// map after hardening: 2 GiB.
///
/// `native-procs` is again the empirical basis: enumerating and serializing a
/// full process table of over a thousand real, live processes on this
/// project's own development machine peaked at a small fraction of this --
/// see this module's own tests and the manual verification recorded in
/// `docs/superpowers/plans/native-command-hardening-report.md`. 2 GiB is
/// comfortably tighter than "no limit at all" (which is what every native
/// command inherited before this module existed) while leaving generous
/// headroom for a process table an order of magnitude larger than anything
/// observed in practice.
///
/// This limit (`RLIMIT_AS`) is the one entry in this module's table that
/// genuinely can't be enforced on every platform this project supports:
/// macOS's kernel (XNU) refuses every attempt to set it at all, always
/// failing with `EINVAL` -- confirmed directly against a real machine (even
/// the shell's own `ulimit -v`, which calls the identical `setrlimit(2)`
/// under the hood, fails the same way there). `harden_resource_limits`
/// handles that exactly the way its own doc comment says any single
/// unsupported limit should be handled: the failure is recorded and
/// surfaced, but every *other* limit is still applied regardless. On Linux,
/// where the kernel does enforce it, this cap takes effect for real.
pub const MAX_ADDRESS_SPACE_BYTES: libc::rlim_t = 2 * 1024 * 1024 * 1024;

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

/// The pure clamping arithmetic `lower_rlimit` applies before ever calling
/// `setrlimit(2)`: given the limit's `current` (soft, hard) pair (as already
/// read back via `getrlimit(2)`) and the `desired` (soft, hard) pair this
/// module wants to lower it to, computes the actual pair that will be
/// requested -- never a hard limit above whatever hard limit is already in
/// force (an unprivileged process can never raise its own hard limit, so
/// asking for one above the current value would just fail outright), and
/// never a soft limit above the hard limit that results.
///
/// Split out from `lower_rlimit` specifically so this clamping logic has its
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
/// passing test elsewhere in the same binary (`RLIMIT_NOFILE`/`RLIMIT_NPROC`
/// clamped down to this module's own low production values starved whatever
/// that other test needed). See
/// `harden_resource_limits_actually_lowers_every_limit_it_claims_to`'s own
/// doc comment for how the one test that *does* need to confirm the real
/// syscall path works end-to-end avoids that same trap.
fn clamp_target(
    current: (libc::rlim_t, libc::rlim_t),
    desired: (libc::rlim_t, libc::rlim_t),
) -> (libc::rlim_t, libc::rlim_t) {
    let (_, current_hard) = current;
    let (soft, hard) = desired;
    let target_hard = if current_hard == libc::RLIM_INFINITY {
        hard
    } else {
        hard.min(current_hard)
    };
    let target_soft = soft.min(target_hard);
    (target_soft, target_hard)
}

/// Lowers a single resource limit to `(soft, hard)`, via `clamp_target`
/// above, against whatever hard limit the process already has.
fn lower_rlimit(resource: libc::c_int, soft: libc::rlim_t, hard: libc::rlim_t) -> CrushResult<()> {
    let mut current = MaybeUninit::<libc::rlimit>::uninit();
    // Safety: `resource` is always one of the `libc::RLIMIT_*` constants below,
    // and `current` is a valid, properly-sized, properly-aligned
    // `MaybeUninit<libc::rlimit>` whose pointer is passed as the required
    // out-parameter -- exactly `getrlimit(2)`'s documented contract.
    let res = unsafe { libc::getrlimit(resource, current.as_mut_ptr()) };
    if res != 0 {
        return Err(CrushError::from(std::io::Error::last_os_error()));
    }
    // Safety: `getrlimit` returned success above, so the kernel has fully
    // initialized `current`.
    let current = unsafe { current.assume_init() };

    let (target_soft, target_hard) =
        clamp_target((current.rlim_cur, current.rlim_max), (soft, hard));

    let new_limit = libc::rlimit {
        rlim_cur: target_soft,
        rlim_max: target_hard,
    };
    // Safety: same contract as `getrlimit` above, but for the in-parameter
    // `setrlimit(2)` takes instead.
    let res = unsafe { libc::setrlimit(resource, &new_limit) };
    if res != 0 {
        return Err(CrushError::from(std::io::Error::last_os_error()));
    }
    Ok(())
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
pub fn harden_resource_limits() -> CrushResult<()> {
    let mut failures = Vec::new();

    let mut try_lower = |name: &str, resource: libc::c_int, soft: libc::rlim_t, hard: libc::rlim_t| {
        if let Err(e) = lower_rlimit(resource, soft, hard) {
            failures.push(format!("{}: {}", name, e.message()));
        }
    };

    // Non-negotiable, no exceptions: see this function's own doc comment.
    try_lower("RLIMIT_CORE", libc::RLIMIT_CORE, 0, 0);
    try_lower(
        "RLIMIT_NOFILE",
        libc::RLIMIT_NOFILE,
        MAX_OPEN_FILES,
        MAX_OPEN_FILES,
    );
    try_lower(
        "RLIMIT_NPROC",
        libc::RLIMIT_NPROC,
        MAX_PROCESSES,
        MAX_PROCESSES,
    );
    try_lower(
        "RLIMIT_AS",
        libc::RLIMIT_AS,
        MAX_ADDRESS_SPACE_BYTES,
        MAX_ADDRESS_SPACE_BYTES,
    );
    try_lower(
        "RLIMIT_FSIZE",
        libc::RLIMIT_FSIZE,
        MAX_FILE_SIZE_BYTES,
        MAX_FILE_SIZE_BYTES,
    );
    try_lower(
        "RLIMIT_MEMLOCK",
        libc::RLIMIT_MEMLOCK,
        MAX_LOCKED_MEMORY_BYTES,
        MAX_LOCKED_MEMORY_BYTES,
    );

    if failures.is_empty() {
        Ok(())
    } else {
        error(format!(
            "failed to lower resource limit(s): {}",
            failures.join("; ")
        ))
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
        // documented guarantee).
        let (soft, hard) = clamp_target((0, libc::RLIM_INFINITY), (64, 64));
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
    #[test]
    fn harden_resource_limits_actually_lowers_every_limit_it_claims_to() {
        const CHILD_ENV_VAR: &str = "CRUSH_LANG_HARDEN_TEST_IS_CHILD";
        const TEST_NAME: &str =
            "native_hardening::tests::harden_resource_limits_actually_lowers_every_limit_it_claims_to";

        if std::env::var_os(CHILD_ENV_VAR).is_some() {
            run_as_isolated_child();
            // `run_as_isolated_child` always exits the process itself; it
            // never returns, on success or failure.
            unreachable!("run_as_isolated_child did not exit the process");
        }

        let exe = std::env::current_exe().expect("current_exe");
        let output = std::process::Command::new(exe)
            .args(["--exact", TEST_NAME, "--nocapture"])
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
    }

    /// Reads back `(soft, hard)` for `resource` via a direct `getrlimit(2)`
    /// call, for `run_as_isolated_child`'s own use -- it never uses the
    /// ordinary `assert!`/panic machinery (see that function's own doc
    /// comment for why), so a plain tuple return rather than an
    /// assertion-bearing helper is what it actually needs here.
    fn current_rlimit(resource: libc::c_int) -> (libc::rlim_t, libc::rlim_t) {
        let mut current = MaybeUninit::<libc::rlimit>::uninit();
        let res = unsafe { libc::getrlimit(resource, current.as_mut_ptr()) };
        if res != 0 {
            eprintln!("getrlimit failed: {}", std::io::Error::last_os_error());
            std::process::exit(1);
        }
        let current = unsafe { current.assume_init() };
        (current.rlim_cur, current.rlim_max)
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

        let (soft, hard) = current_rlimit(libc::RLIMIT_CORE);
        check!(soft == 0 && hard == 0, "RLIMIT_CORE not zeroed: ({}, {})", soft, hard);

        let (soft, hard) = current_rlimit(libc::RLIMIT_NOFILE);
        check!(
            soft <= MAX_OPEN_FILES && hard <= MAX_OPEN_FILES,
            "RLIMIT_NOFILE not lowered: ({}, {})",
            soft,
            hard
        );

        let (soft, hard) = current_rlimit(libc::RLIMIT_NPROC);
        check!(
            soft <= MAX_PROCESSES && hard <= MAX_PROCESSES,
            "RLIMIT_NPROC not lowered: ({}, {})",
            soft,
            hard
        );

        let (soft, hard) = current_rlimit(libc::RLIMIT_FSIZE);
        check!(
            soft <= MAX_FILE_SIZE_BYTES && hard <= MAX_FILE_SIZE_BYTES,
            "RLIMIT_FSIZE not lowered: ({}, {})",
            soft,
            hard
        );

        let (soft, hard) = current_rlimit(libc::RLIMIT_MEMLOCK);
        check!(soft == 0 && hard == 0, "RLIMIT_MEMLOCK not zeroed: ({}, {})", soft, hard);

        // RLIMIT_AS gets one documented exception: macOS/XNU's kernel refuses
        // to enforce a virtual-memory limit at all -- confirmed directly
        // against a real machine (even the shell's own `ulimit -v`, the same
        // `setrlimit(2)` call under a different name, fails with EINVAL
        // there). That's precisely the "a particular limit can't be lowered
        // on some platform" case `harden_resource_limits`'s own doc comment
        // describes: every other limit above must still have changed
        // regardless, and the aggregate result is allowed to be `Err` only
        // if every failure it names is `RLIMIT_AS`.
        let (as_soft, as_hard) = current_rlimit(libc::RLIMIT_AS);
        let as_actually_lowered =
            as_soft <= MAX_ADDRESS_SPACE_BYTES && as_hard <= MAX_ADDRESS_SPACE_BYTES;
        match &result {
            Err(e) => {
                check!(
                    e.message().contains("RLIMIT_AS"),
                    "harden_resource_limits failed for a reason other than the known \
                     RLIMIT_AS platform limitation: {}",
                    e.message()
                );
                check!(
                    !as_actually_lowered,
                    "RLIMIT_AS was reported as failed but was actually lowered anyway"
                );
            }
            Ok(()) => check!(as_actually_lowered, "RLIMIT_AS not lowered despite Ok result"),
        }

        std::process::exit(0)
    }
}
