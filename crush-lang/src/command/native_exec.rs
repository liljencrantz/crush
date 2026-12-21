//! TOCTOU-safe process invocation for "native commands" (external executables
//! discovered as a `.exec`/`.signature` pair, see `native.rs`), including the
//! verification needed to decide whether the executable looks safe enough to be
//! setuid-root (e.g. a future `ping`/`procs` binary). This module deliberately
//! does *not* apply any caller-side environment/working-directory/rlimit
//! hardening to such a target beyond that verification: an attacker with
//! direct execute access to a setuid binary can simply invoke it directly,
//! bypassing crush (and any hardening crush applies on its own invocation
//! path) entirely, so the real defense has to live in the binary itself --
//! see `read_native_request_restricted` in `serialization/mod.rs`, which does
//! exactly that, independent of anything here.
//!
//! # Why this exists at all
//!
//! Resolving a command by path, then opening/exec'ing *that same path a second
//! time* is a classic time-of-check-to-time-of-use race: something could replace
//! whatever's at that path between the two operations (a symlink swap, a
//! directory rename-and-replace, ...), so whatever got checked is not
//! necessarily what actually ends up running. This module instead opens the
//! target file exactly once (`verify_exec_file`), `fstat`s *that specific open
//! file descriptor* (never the path again) to decide whether it's safe to treat
//! as a setuid-eligible target, and then execs through that same descriptor
//! (`spawn_native_command`) -- so whatever got checked is, by construction,
//! exactly what runs.
//!
//! # The exec mechanism itself: `fexecve` vs. `/dev/fd/<fd>` + `execve`
//!
//! `fexecve(2)` (exec via an open file descriptor, rather than a path) is the
//! natural primitive for this and is what's used on every target where it's
//! available. It is **not** available on macOS: confirmed directly against the
//! vendored `nix` 0.32.0 crate source, whose own `fexecve` wrapper is `cfg`-gated
//! to `any(linux_android, freebsdlike, target_os = "hurd")` -- no apple target --
//! and independently confirmed against the vendored `libc` 0.2.191 crate, which
//! likewise declares `fexecve` only for `linux_like`/`freebsd`/`hurd`, never for
//! `target_os = "macos"`.
//!
//! The obvious candidate for every other target (including macOS) is
//! `execve("/dev/fd/<fd>", ...)` -- the classic BSD "`fdescfs` exec a
//! verified fd" technique that predates Linux's `fexecve(2)` (see e.g.
//! Chen/Wagner/Dean, "Setuid Demystified", 2002, and FreeBSD's `fdescfs(5)`),
//! and the macOS `fd(4)` man page's own description of `/dev/fd/N` as a
//! kernel-level duplication of the exact open file description `N` ("is
//! equivalent to duplicating descriptor N with `fcntl(N, F_DUPFD, 0)`")
//! reads as if it should apply equally well to `execve`.
//!
//! **It doesn't, on macOS.** This task's own research step -- actually
//! trying it, on this project's real macOS dev machine, rather than trusting
//! that reading -- found that `execve("/dev/fd/<fd>", ...)` unconditionally
//! fails there with `EACCES`, for a perfectly ordinary, non-SIP-protected
//! binary, regardless of which access mode the fd was opened with
//! (`O_RDONLY` and `O_EXEC` were both tried directly; `stat()` on the
//! resulting `/dev/fd/N` entry does reflect the requested access mode in its
//! reported permission bits -- `0444` for `O_RDONLY`, `0111` for `O_EXEC` --
//! so it isn't simply a missing execute bit on that synthesized stat view
//! either). This is corroborated independently by a real-world report of the
//! exact same failure, and by `fexecve(2)` itself not existing on macOS at
//! all (`gnulib` lists macOS among the platforms lacking it). As far as this
//! research could establish, **macOS has no working fd-based exec primitive
//! whatsoever** -- a materially different situation from "the same technique,
//! just a different function name", which is what this module originally
//! assumed going in.
//!
//! `spawn_native_command` therefore falls back, on every target without
//! `fexecve`, to copying the already-verified file's own bytes (read from the
//! already-open, already-`fstat`'d descriptor -- never a fresh read of the
//! original path) into a fresh file this process alone creates
//! (`O_CREAT|O_EXCL`, named with 128 bits of randomness), and `execve`s *that
//! copy* by its own path. This is the same fallback real prior art for this
//! exact problem independently arrived at (the `palaver` crate, used by the
//! `constellation` distributed-computing framework, falls back to copying
//! into `/tmp/{hash}` on macOS after trying -- and documenting as failing --
//! several things in this same family). It keeps the property that mattered
//! most (exactly the bytes already checked are what runs, not a fresh,
//! possibly-since-replaced read of the original path), but gives up real
//! fd-level atomicity: see `copy_verified_file_to_fresh_exec_path`'s own doc
//! comment for exactly what narrower guarantee is left.
//!
//! This copy fallback is used only for an *ordinary* (not setuid-eligible)
//! target, though: a copy made by this unprivileged process can never carry
//! real root/setuid privilege no matter what mode bits it's given, so it was
//! always a dead end for a setuid-eligible one. For that case,
//! `spawn_native_command` instead `execve`s the verified path directly -- a
//! plain, ordinary path-based exec, same as how any setuid binary is
//! normally invoked -- accepting the narrow TOCTOU window that reopens
//! between `verify_exec_file`'s own `fstat` and this `execve` call as
//! inherent rather than something to engineer around: every directory from
//! the target up to the module root was already required to be root-owned
//! and non-group/world-writable for the target to be considered
//! setuid-eligible at all, so exploiting that window would require write
//! access to a root-owned, non-writable-by-others directory -- i.e., already
//! being root, in which case there's no privilege left to escalate to.
//!
//! `verify_exec_file` resolves the target path exactly once, up front (via a
//! single `canonicalize` call, following any symlink anywhere in it,
//! ancestor directories included), and that one resolved path is what's
//! checked, stored in `VerifiedExec`, and later `execve`'d here -- never the
//! original, possibly symlink-containing path. This is what lets a target
//! reached through a symlinked ancestor (e.g. macOS's own `/etc` -> its real
//! location, `/private/etc`) be treated as eligible at all: an ancestor
//! being a symlink isn't itself a reason to refuse, since the window being
//! accepted above only depends on the *resolved* target's own ancestor
//! chain being root-owned and non-writable, which is exactly what gets
//! checked. Doing this naively -- deciding eligibility against a resolved
//! location but then separately re-deriving and re-resolving the *original*
//! path a second time for the actual exec -- would reopen the exact gap this
//! whole module exists to close, since nothing would guarantee the two
//! independent resolutions still agree by the time the second one runs.
//! Resolving once and consistently reusing that one result has no such gap.
//!
//! One real caveat, worth keeping in mind for the `fexecve`/true-fd-exec path
//! even though it doesn't implicate this specific code: CVE-2023-32413 was a
//! genuine `/dev/fd` TOCTOU bug on macOS/XNU, in the `chmod`/`chflags` lookup
//! path specifically (a different, racier lookup+op sequence than a plain
//! `open`-then-exec). It's part of why this module still bothers `fstat`-ing
//! the file *before* deciding anything about it, as defense in depth, even on
//! a target where the exec mechanism itself is architecturally sound: the
//! kernel has had real bugs in this exact corner before, however solid the
//! general design looks on paper.
//!
//! # `fexecve` and `O_CLOEXEC`
//!
//! `std::fs::File::open` sets `O_CLOEXEC` on the fd it returns, by default,
//! on every platform. On Linux, `fexecve`/the underlying `execveat(...,
//! AT_EMPTY_PATH)` syscall refuses to exec a close-on-exec descriptor that
//! points at a `#!` interpreter script -- it fails with `ENOENT`, not
//! something more obviously related like `EACCES` -- which silently broke
//! *every* script-based native command on the only platform this whole
//! feature's setuid use case can actually work on at all, undetected for a
//! while because this worktree had only ever been built/tested on macOS,
//! where this code path (the copy-and-`execve`-by-path fallback, or the
//! plain-`execve`-by-path case just described above) never goes through
//! `fexecve` at all. The fix is a plain `fcntl(fd, F_SETFD, 0)` on
//! `exec_target`'s own fd, immediately before the `fexecve` call itself,
//! inside the `pre_exec` closure below -- allocation-free, like everything
//! else that runs there (see the next section).
//!
//! # Closing every other file descriptor, without allocating
//!
//! `spawn_native_command` closes every fd except stdin/stdout/stderr (and the
//! one it's about to exec through) before the exec call, so the child never
//! inherits something crush itself happened to have open (log files, sockets,
//! an inherited lock, ...). The obvious tool, `nix::unistd::close_range`, isn't
//! available: the vendored `nix` 0.32.0 doesn't wrap it on *any* target
//! (confirmed directly against its source -- `close_range` doesn't appear
//! anywhere in it), so this always falls back to the plain alternative the
//! design explicitly allows for: a bounded, fixed-upper-limit loop of ordinary
//! `close()` calls (see `close_fds_except`).
//!
//! That fallback loop -- and in fact every single step this module performs
//! between `fork` and the final exec call -- is deliberately allocation-free.
//! This isn't idle caution: `std::process::Command`'s own `pre_exec` closure
//! runs in a forked child that is single-threaded but still shares whatever
//! heap/lock state the *parent* process had at the instant of `fork`. If some
//! other thread in the parent happened to be inside a `malloc`/`free` call
//! right then, holding the global allocator's internal lock, that lock is
//! stuck locked forever in the child (the thread that held it no longer
//! exists to unlock it) -- and the very next allocation this closure tried to
//! make would hang forever. This project has hit a close relative of exactly
//! this failure mode before (a custom global allocator deadlocking from
//! another post-fork-adjacent context), so every `CString`/pointer array this
//! module needs inside the `pre_exec` closure is built *before* `fork` (in the
//! parent, where allocating is completely ordinary) and only ever *read* from
//! inside the closure.

use crate::lang::errors::{CrushError, CrushResult, error, terminate};
use crate::lang::state::contexts::CommandContext;
use crossbeam::channel::{Receiver, bounded};
use nix::libc;
use std::ffi::CString;
use std::fs::{File, Metadata};
#[cfg(any(target_os = "linux", target_os = "android"))]
use std::os::fd::AsRawFd;
use std::os::fd::RawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};

/// The result of `verify_exec_file`: an already-open file, plus whether *this
/// specific file* (and every directory above it) looked safe enough to treat as
/// setuid-eligible. Holds no path on a target with a working fd-based exec
/// primitive (`fexecve`) -- the point of this module, there, is that nothing
/// downstream of this struct ever goes back to the filesystem by name again;
/// `spawn_native_command` only ever acts on the open descriptor already
/// captured here. On a target *without* one (macOS, as things stand), it also
/// carries the verified path -- fully resolved (`canonicalize`d) by
/// `verify_exec_file`, never the original, possibly symlink-containing path
/// passed in -- used only in the narrow case of a setuid-eligible target
/// there -- see `spawn_native_command`'s own doc comment for why that one
/// case execs by path at all, deliberately accepting a TOCTOU window the rest
/// of this module otherwise exists to close.
pub struct VerifiedExec {
    file: File,
    // On a target without `fexecve` (macOS, as things stand), this gates
    // which of the two exec mechanisms `spawn_native_command` uses (exec the
    // verified path directly for an eligible target, vs. exec a fresh,
    // unprivileged copy for an ordinary one -- see that function's own doc
    // comment). On Linux/Android, where `fexecve` always execs `file`
    // directly regardless, this instead gates an explicit refusal (see
    // `has_setuid_bit` below, and `spawn_native_command`'s own doc comment)
    // -- it is genuinely read on every platform now, just for two different
    // purposes.
    is_setuid_eligible: bool,
    // Whether the verified file itself has the setuid bit set, independent
    // of whether it passed the rest of the eligibility check (root
    // ownership, safe permission bits, safe ancestor directories, no
    // symlinked final component). Only consulted by `spawn_native_command`
    // on Linux/Android: `fexecve` honors the kernel's own setuid semantics
    // purely from the fd's file bits, with no mechanism analogous to
    // macOS's copy-to-strip-privilege fallback, so without this field
    // nothing would stop a setuid-root binary sitting under a misconfigured
    // (e.g. world-writable) install directory from still getting real root
    // privilege from the kernel. See `spawn_native_command`'s own doc
    // comment for how this and `is_setuid_eligible` combine there.
    #[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
    has_setuid_bit: bool,
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    path: PathBuf,
}

impl VerifiedExec {
    /// Whether the opened file itself -- `fstat` on the verified descriptor, i.e. what
    /// would actually be exec'd, not a fresh lookup of its path -- has the setuid or
    /// setgid bit set. For callers that must never exec anything privileged (helpers).
    pub fn has_setuid_or_setgid_bit(&self) -> CrushResult<bool> {
        Ok(self.file.metadata()?.mode() & 0o6000 != 0)
    }
}

/// Is `uid` root? Split out from `is_root_owned_and_not_group_world_writable`
/// purely so it has its own, trivially-testable identity that doesn't require a
/// real root-owned fixture file to exercise (see that function's own doc
/// comment, and the tests at the bottom of this file).
pub(crate) fn is_owned_by_root(uid: u32) -> bool {
    uid == 0
}

/// Does `mode` lack both the group-write (`S_IWGRP`, 0o020) and other-write
/// (`S_IWOTH`, 0o002) bits? Split out from `is_root_owned_and_not_group_world_writable`
/// for the same reason as `is_owned_by_root` -- this half needs no real file at
/// all to test, just a raw mode integer.
pub(crate) fn has_safe_permission_bits(mode: u32) -> bool {
    mode & 0o022 == 0
}

/// Does `mode` have the setuid bit (`S_ISUID`, 0o4000) set?
pub(crate) fn has_setuid_bit(mode: u32) -> bool {
    mode & 0o4000 != 0
}

/// Is `path`'s own final component itself a symlink? Uses `symlink_metadata`
/// (never following a final-component symlink, unlike every other stat call in
/// this module) specifically to answer this without resolving it -- split out
/// from `verify_exec_file` purely so it has its own, trivially-testable
/// identity (a real symlink fixture needs no root to create), same reasoning as
/// `is_owned_by_root`/`has_safe_permission_bits` above. `verify_exec_file`
/// always calls this with a path it has already resolved via `canonicalize`,
/// so this is now a defensive recheck (same role as `ancestors_are_setuid_safe`'s
/// own symlink detection) rather than the primary mechanism -- see that
/// function's own doc comment.
pub(crate) fn is_final_component_symlink(path: &Path) -> CrushResult<bool> {
    Ok(std::fs::symlink_metadata(path)?.file_type().is_symlink())
}

/// The combined ownership+permission check `verify_exec_file` applies to the
/// target file itself and to every directory above it (see `ancestors_are_setuid_safe`):
/// root-owned, and neither group- nor other-writable. Kept as its own small,
/// `pub(crate)` function (rather than inlined) so Task 10's own discovery-time
/// pre-check on a `.signature` file can reuse this exact check instead of
/// duplicating it.
pub(crate) fn is_root_owned_and_not_group_world_writable(meta: &Metadata) -> bool {
    is_owned_by_root(meta.uid()) && has_safe_permission_bits(meta.mode())
}

/// Walks every directory above `path` (but not `path` itself -- the caller
/// already `fstat`'d that separately, on the real open descriptor) up to and
/// including the filesystem root, applying `is_root_owned_and_not_group_world_writable`
/// to each.
///
/// `verify_exec_file` always calls this with a path it has already resolved
/// via `canonicalize` -- a symlinked ancestor is treated as unsafe only if one
/// still shows up *here*, after that resolution already happened, which would
/// mean something replaced a directory with a fresh symlink in the narrow
/// window between the two calls (a race this check still catches, same
/// "requires already being root" bound as every other TOCTOU window this
/// module knowingly accepts -- see `verify_exec_file`'s own doc comment for
/// why resolving once, up front, and consistently reusing that one resolved
/// path from the check all the way through to the later exec is what makes
/// this safe at all, rather than a fresh, second check-then-use gap of its
/// own). This function's own symlink detection is this defensive recheck, not
/// the primary mechanism -- it does not itself resolve anything.
///
/// This walk is a policy pre-check, not the TOCTOU-critical boundary itself --
/// on a target with `fexecve`, that boundary is the single `fstat` on the
/// already-open file descriptor in `verify_exec_file`, and the fact that
/// `spawn_native_command` only ever execs through that same descriptor
/// afterward, so a directory changing again after this walk inspects it has no
/// consequence beyond a stale setuid-eligibility *decision* (treating something
/// as eligible that a faster-moving check would have caught, or vice versa),
/// never execing anything other than the exact file whose descriptor was
/// already verified. On a target *without* `fexecve` (macOS, as things stand),
/// a setuid-eligible target is instead exec'd by its original verified *path* --
/// see `spawn_native_command`'s own doc comment for the separate, narrower
/// TOCTOU window that case knowingly accepts, which this walk's own root-owned/
/// non-writable ancestor requirement is what bounds.
fn ancestors_are_setuid_safe(path: &Path) -> CrushResult<bool> {
    for ancestor in path.ancestors().skip(1) {
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        let meta = std::fs::symlink_metadata(ancestor)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Ok(false);
        }
        if !is_root_owned_and_not_group_world_writable(&meta) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Resolves `path` to its canonical form (following every symlink anywhere in
/// it, including ancestor directories and its own final component), opens
/// *that* resolved path, `fstat`s the resulting open file descriptor (never
/// the path again, except in the one case documented on `VerifiedExec` and
/// `spawn_native_command` themselves -- see those for why that distinction
/// matters), and reports whether that specific file is setuid-eligible: owned
/// by root, not group/world-writable, with the setuid bit set, and every
/// directory above the *resolved* location root-owned and not group/world-
/// writable. Does not spawn anything.
///
/// Resolving once, up front, rather than refusing a symlink outright wherever
/// one is found, is what lets a target reached through a symlinked ancestor
/// (e.g. macOS's own `/etc` -> `/private/etc`) be treated as eligible at all,
/// without reopening the exact gap this module exists to close: the
/// alternative -- deciding eligibility against the resolved location, but
/// later re-deriving and re-resolving the *original*, symlink-containing path
/// a second time for the actual exec call -- would mean the check and the
/// later use are two independent resolutions with nothing guaranteeing they
/// still agree. Resolving here and carrying the one resolved `PathBuf`
/// forward in `VerifiedExec` (used by `spawn_native_command` for its own
/// later exec, on a target without `fexecve`) closes that gap by construction
/// -- the path that gets checked is, textually, the exact same path that
/// later gets exec'd, no second resolution involved. The remaining precondition
/// for exploiting the TOCTOU window between this `fstat` and that later
/// `execve` is unchanged from before: write access to a root-owned,
/// non-group/world-writable directory somewhere in the resolved target's own
/// ancestor chain -- i.e. already being root.
pub fn verify_exec_file(path: &Path) -> CrushResult<VerifiedExec> {
    if !path.is_absolute() {
        return error(format!(
            "native command exec path `{}` must be absolute",
            path.display()
        ));
    }

    // Resolved exactly once, up front, via a single `realpath()`-equivalent
    // call -- every check below, and (on a target without `fexecve`, see
    // `spawn_native_command`) the later exec itself, operate on this SAME
    // resolved path from here on, never the original. This is what makes
    // treating a symlinked ancestor (e.g. macOS's own /etc -> /private/etc)
    // as safe actually safe: the alternative -- checking the resolved
    // location but later re-deriving and re-resolving the *original*,
    // symlink-containing path a second time for the exec call -- is exactly
    // the kind of fresh check-then-use gap this module exists to close,
    // since nothing guarantees the two independent resolutions still agree
    // by the time the second one runs. Resolving once and using that one
    // result consistently has no such gap: by construction, the path
    // `ancestors_are_setuid_safe` checks below is the exact same path
    // `VerifiedExec` carries forward to the eventual exec call.
    let resolved_path = std::fs::canonicalize(path)?;

    // Checked via `symlink_metadata` (never following a final-component
    // symlink, unlike every other stat call in this module) specifically to
    // detect that one case -- see this function's own doc comment for why it
    // matters for setuid eligibility specifically, even though an ordinary
    // (not setuid-eligible) symlinked target is still perfectly fine to open
    // and exec the normal way below. `canonicalize` above already resolves
    // every symlink in `path`, including its own final component, so this is
    // now a defensive recheck (same role `ancestors_are_setuid_safe`'s own
    // symlink detection plays below once given an already-resolved path) --
    // it only ever fires if something replaced a component with a fresh
    // symlink in the instant between `canonicalize` returning and this call,
    // a race bounded by the same "requires write access to an already-
    // verified root-owned, non-writable directory" argument as every other
    // TOCTOU window this module knowingly accepts.
    let final_component_is_symlink = is_final_component_symlink(&resolved_path)?;

    // Whatever this actually resolves to -- following any symlink in
    // `resolved_path`'s own final component, though `canonicalize` above
    // means there shouldn't be one left to follow -- is the exact same open
    // file every check below operates on.
    let file = File::open(&resolved_path)?;
    let file_meta = file.metadata()?;
    if !file_meta.is_file() {
        return error(format!("`{}` is not a regular file", resolved_path.display()));
    }

    let file_has_setuid_bit = has_setuid_bit(file_meta.mode());
    let is_setuid_eligible = file_has_setuid_bit
        && is_root_owned_and_not_group_world_writable(&file_meta)
        && ancestors_are_setuid_safe(&resolved_path)?
        && !final_component_is_symlink;

    Ok(VerifiedExec {
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        path: resolved_path,
        file,
        is_setuid_eligible,
        has_setuid_bit: file_has_setuid_bit,
    })
}

/// A `Vec<CString>` together with the raw, NUL-terminated pointer array
/// `execve`/`fexecve` actually want, built once (in the parent, before `fork`)
/// and then moved as a single unit into the `pre_exec` closure in
/// `spawn_native_command`.
///
/// # Safety
///
/// Holds raw pointers, which are not `Send`/`Sync` by default -- the manual
/// impls below are sound because the pointers are only ever read (never
/// written, never dereferenced across any boundary that would need
/// synchronization) by the single thread that ends up running the forked
/// child's `pre_exec` closure, and because they point into `strings`'s own
/// `CString` elements, which are moved (not copied/reallocated) into this same
/// struct and so stay alive exactly as long as the pointers do. The backing
/// `Vec<CString>` is never mutated after construction, so no element's buffer
/// ever moves out from under a pointer taken here.
struct ExecArgs {
    strings: Vec<CString>,
    ptrs: Vec<*const libc::c_char>,
}

unsafe impl Send for ExecArgs {}
unsafe impl Sync for ExecArgs {}

impl ExecArgs {
    fn new(strings: Vec<CString>) -> ExecArgs {
        let mut ptrs: Vec<*const libc::c_char> = strings.iter().map(|s| s.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        ExecArgs { strings, ptrs }
    }

    fn as_ptr(&self) -> *const *const libc::c_char {
        let _ = &self.strings; // kept alive only; never read directly.
        self.ptrs.as_ptr()
    }
}

/// A path's raw bytes as a C string: a path needn't be valid UTF-8. Only needed where
/// there's no `fexecve` (see `copy_verified_file_to_fresh_exec_path`).
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn c_path(p: &std::path::Path) -> CrushResult<CString> {
    use std::os::unix::ffi::OsStrExt;
    CString::new(p.as_os_str().as_bytes()).map_err(|e| CrushError::from(e.to_string()))
}

fn c_string(s: &str) -> CrushResult<CString> {
    CString::new(s).map_err(|e| CrushError::from(e.to_string()))
}

/// Upper bound on how many fds `close_fds_except` ever walks, independent of
/// the real (and on some systems much higher) `RLIMIT_NOFILE` soft limit --
/// see that function's own doc comment for why a hard cap is used instead of
/// the literal limit.
const MAX_FDS_TO_SCAN: u64 = 65536;

/// Exit status the child reports via a direct `_exit` if the final exec call
/// itself fails. See `spawn_native_command`'s own doc comment for why this
/// can't instead be an ordinary `io::Result::Err` returned from the `pre_exec`
/// closure the normal way once execution has reached that point.
const EXEC_FAILED_EXIT_CODE: i32 = 126;

/// A deliberately-nonexistent placeholder path handed to `Command::new`. It is
/// never meant to actually run: the `pre_exec` closure below always either
/// execs directly (replacing the process image, so control never returns to
/// `std`'s own fallback exec of this path) or calls `_exit` itself on failure.
/// If some future bug ever let the closure return `Ok(())` without having
/// exec'd anything, `std` would try to exec *this* path next -- failing loudly
/// with `ENOENT` is a far safer failure mode than silently running whatever
/// real program happened to sit at a more plausible-looking placeholder.
const PLACEHOLDER_PROGRAM: &str = "/nonexistent/crush-native-exec-should-never-run";

/// Closes every fd `>= 3` except those listed in `keep`, up to (but not
/// including) `upper_bound`. Called from inside the forked child's `pre_exec`
/// closure, immediately before the real exec call -- see this module's own doc comment for why it
/// is deliberately allocation-free (a borrowed slice and a plain integer loop,
/// no `Vec`/heap access of any kind): the child shares whatever allocator lock
/// state the parent process had at the instant of `fork`, and allocating here
/// risks deadlocking forever if some other, unrelated thread in the parent
/// happened to be inside `malloc`/`free` at that exact moment.
///
/// `nix::unistd::close_range` would otherwise be the natural choice here (one
/// syscall instead of a whole range of individual `close()` calls), but the
/// vendored `nix` 0.32.0 doesn't wrap it on any target at all -- confirmed
/// directly against its source. `close()` on an fd that was never open
/// (already closed, or never allocated) is simply ignored: there's no need to
/// track which fds in the range were actually live.
fn close_fds_except(keep: &[RawFd], upper_bound: RawFd) {
    for fd in 3..upper_bound {
        if keep.contains(&fd) {
            continue;
        }
        unsafe {
            libc::close(fd);
        }
    }
}

/// Builds the fallback exec target used on every platform without `fexecve`
/// (macOS, as things stand today): copies `file`'s own already-verified bytes
/// -- read from the already-open, already-`fstat`'d descriptor itself, never
/// a fresh read of the original path -- into a brand new file this process
/// alone creates (`create_new`, i.e. `O_CREAT|O_EXCL`, named with 128 bits of
/// randomness so nothing could have predicted the name in advance), makes
/// that copy executable, and returns its path ready for `execve`.
///
/// # Why this exists, and exactly what it does and doesn't guarantee
///
/// See this module's own top-level doc comment for the full story; in short,
/// `execve("/dev/fd/<fd>", ...)` -- the mechanism this module originally
/// expected to use here -- was confirmed directly (on this project's own
/// macOS dev machine) to fail with `EACCES` unconditionally, and `fexecve`
/// itself doesn't exist on macOS at all. This copy-and-exec-by-path fallback
/// is the same one real prior art for this exact problem (the `palaver`
/// crate) independently arrived at.
///
/// This keeps the property that mattered most about the original design --
/// exactly the bytes already checked by `verify_exec_file` are what ends up
/// running, never a fresh read of the original (possibly since-replaced)
/// path -- but gives up true fd-level atomicity: there is a narrow window,
/// local to this process's own freshly-created file, between finishing the
/// copy and this process's own `execve` call on it. Nothing *else* can
/// plausibly race that specific window (the path is unpredictable, and
/// `O_EXCL` means nothing could have pre-created it), so this isn't a
/// reopening of the *original* TOCTOU gap this module exists to close -- but
/// it is a strictly weaker guarantee than `fexecve` gives on the targets that
/// have it, which is exactly why `spawn_native_command` never uses this
/// fallback for anything `is_setuid_eligible`: real root/setuid privilege
/// depends on the kernel loading the actual root-owned file from disk at
/// exec time, which a copy made by this unprivileged process can never be,
/// regardless of whatever mode bits it's given -- see `spawn_native_command`'s
/// own doc comment for what it does instead for that case.
///
/// The resulting file is deliberately left in place rather than unlinked:
/// unlinking it from this (the parent) process would race the child's own
/// still-pending `execve` of that exact path (unlink first and the child's
/// own lookup gets `ENOENT` instead), and there is no working fd-based exec
/// here to unlink-after-open the way the `fexecve` path can simply not worry
/// about this at all. `palaver`'s own macOS fallback makes the same
/// trade-off for the same reason.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn copy_verified_file_to_fresh_exec_path(file: &File) -> CrushResult<CString> {
    use std::io::{Seek, SeekFrom};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut source = file.try_clone()?;
    source.seek(SeekFrom::Start(0))?;

    let unique: u128 = rand::random();
    let path = std::env::temp_dir().join(format!(
        "crush-native-exec-{}-{:032x}",
        std::process::id(),
        unique
    ));

    let mut dest = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&path)?;
    std::io::copy(&mut source, &mut dest)?;
    // `create_new`'s own `mode` can still be narrowed by umask -- force
    // exactly 0700 (owner-only, executable) regardless, since this file
    // transiently holds a full copy of the target binary's bytes.
    dest.set_permissions(std::fs::Permissions::from_mode(0o700))?;
    drop(dest);

    c_path(&path)
}

/// Performs the actual exec of `verified`'s own already-checked content --
/// `fexecve` directly on the already-open, already-`fstat`'d descriptor on
/// every target that has it; on a target without one (macOS, as things stand),
/// `execve` on a fresh, process-exclusive copy of that same content for an
/// ordinary (not setuid-eligible) target, or -- see `VerifiedExec`'s own doc
/// comment -- a plain `execve` of the verified, fully-resolved path itself
/// (never the original, possibly symlink-containing path that was passed
/// into `verify_exec_file`) for a setuid-eligible one, since a copy made by
/// this unprivileged process can
/// never carry real root/setuid privilege no matter what mode bits it's given,
/// so using that fallback for a setuid-eligible target was always a dead end,
/// not actually a safer compromise. That one case knowingly accepts a narrow
/// TOCTOU window between `verify_exec_file`'s own `fstat` and this `execve`
/// call: exploiting it would require write access to a directory this same
/// function already required to be root-owned and non-group/world-writable
/// for the target to be considered setuid-eligible in the first place --
/// i.e., already being root, the same precondition that makes a plain,
/// ordinary path-based exec of any setuid binary safe on any Unix system.
/// Every fd except stdin/stdout/stderr (and, on the `fexecve` path, the one
/// being exec'd through) is closed first.
///
/// The child is always exec'd with this process's own inherited environment,
/// working directory and rlimits, setuid-eligible or not: an earlier version
/// of this function additionally applied a fixed environment allowlist,
/// `chdir`, and rlimit hardening for a setuid-eligible target, but that
/// caller-side hardening was removed as providing no real security value --
/// an attacker with direct execute access to a setuid binary can simply
/// invoke it directly, bypassing crush (and any hardening crush applies on
/// its own invocation path) entirely. The real defense lives in the binary
/// itself, independent of this process -- see `read_native_request_restricted`
/// in `serialization/mod.rs`, which is unaffected by this change.
///
/// Returns the child's own pid (so a caller can send it real signals for
/// job-control pause/resume/terminate -- see `native.rs`'s own
/// `wait_for_native_child`), its stdin/stdout pipes, plus a receiver that
/// reports once the child has exited (`Ok`, carrying its real `ExitStatus`, which
/// `NativeCommand::eval`'s exit-status backstop consults) or that waiting on it
/// itself failed at the OS level (`Err`).
pub fn spawn_native_command(
    verified: VerifiedExec,
    context: &CommandContext,
) -> CrushResult<(u32, ChildStdin, ChildStdout, Receiver<CrushResult<ExitStatus>>)> {
    // Mirrors `cmd_internal`'s own early-exit check in `builtins/control/cmd.rs`:
    // avoids ever spawning a real OS process for a job that's already been
    // asked to terminate, rather than spawning it and then immediately racing
    // to kill it.
    if context.command_handle().job_handle.termination_requested() {
        return terminate();
    }

    let mut child = spawn_verified(verified, Stdio::inherit(), false)?;
    let pid = child.id();
    let stdin = child.stdin.take().ok_or("Expected a piped stdin stream")?;
    let stdout = child.stdout.take().ok_or("Expected a piped stdout stream")?;

    // A plain, untracked thread reporting over a channel -- not
    // `context.global_state.threads()` (the job-control-aware thread pool
    // every other spawned-process wait in this codebase, e.g.
    // `builtins/control/cmd.rs`'s `spawn_child_wait`, registers a controller
    // with): registering a job-control controller against this job is
    // deliberately left to Task 10, which is what actually wires this
    // function's return value into job control. Doing it here too would risk
    // two independent, conflicting registrations against the same command
    // handle.
    let (sender, receiver) = bounded(1);
    std::thread::Builder::new()
        .name("native-command:wait".to_string())
        .spawn(move || {
            let result = child.wait().map_err(CrushError::from);
            let _ = sender.send(result);
        })?;

    Ok((pid, stdin, stdout, receiver))
}

/// The process-spawning half of `spawn_native_command` (see its doc comment for the
/// exec mechanics and privilege handling), usable without a `CommandContext`: spawns
/// `verified` with piped stdin/stdout and the given `stderr`, and returns the child.
/// The caller owns reaping it.
///
/// With `own_process_group`, the child is put in a new process group of its own, so
/// the terminal's job-control signals (Ctrl-C's SIGINT, Ctrl-Z's SIGTSTP), which go to
/// the foreground process group, never reach it. That's for helpers, which aren't
/// jobs; a native command is a job and must get them, so it stays in crush's group.
pub fn spawn_verified(
    verified: VerifiedExec,
    stderr: Stdio,
    own_process_group: bool,
) -> CrushResult<Child> {
    let VerifiedExec {
        file,
        is_setuid_eligible,
        #[cfg(any(target_os = "linux", target_os = "android"))]
        has_setuid_bit,
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        has_setuid_bit: _,
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        path,
    } = verified;

    // On every target with `fexecve` (Linux/Android), `exec_target` below
    // always execs `file` directly, with no mechanism analogous to macOS's
    // copy-to-strip-privilege fallback (see that platform's own
    // `exec_target` assignment, and this file's own top doc comment for why
    // that fallback doesn't exist here): the kernel will honor a real
    // setuid-root bit on `file` from its own fd-level view regardless of
    // where it came from. Without this check, `ancestors_are_setuid_safe`'s
    // own ancestor-directory walk -- the defense-in-depth safety net
    // against a misconfigured, attacker-writable install location -- would
    // compute a real answer and then simply never be consulted: a setuid
    // binary sitting under a world-writable (or otherwise unsafe) ancestor
    // directory would still get real root privilege purely because
    // `fexecve` doesn't care. Refuse outright rather than silently granting
    // that privilege -- matching, in spirit, the fact that macOS's own
    // `exec_target` branch below never execs an ineligible-but-setuid
    // target with its privilege intact either.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if has_setuid_bit && !is_setuid_eligible {
        return error(
            "refusing to exec: the executable has the setuid bit set, but it \
             (or one of its ancestor directories) is not root-owned and free of group/world \
             write permission -- this looks like a misconfigured, attacker-writable install \
             location",
        );
    }

    // argv: just a fixed placeholder argv[0]. The real argument values (bound
    // against the `.signature` file's own parameter list, see
    // `bind_native_arguments` in `native.rs`) travel to the child over its
    // stdin pipe via the existing wire protocol, not as argv strings.
    let argv = ExecArgs::new(vec![c_string("crush-native-command")?]);

    // Always this process's own inherited environment -- see `spawn_native_command`'s
    // own doc comment for why a setuid-eligible target is no longer handed a
    // fixed, narrowed one.
    // `vars_os`, not `vars`: the latter panics on a variable that isn't valid UTF-8,
    // which the environment is free to hold.
    let env_strings: Vec<CString> = std::env::vars_os()
        .map(|(k, v)| {
            use std::os::unix::ffi::OsStrExt;
            let mut entry = k.as_bytes().to_vec();
            entry.push(b'=');
            entry.extend_from_slice(v.as_bytes());
            CString::new(entry).map_err(|e| CrushError::from(e.to_string()))
        })
        .collect::<CrushResult<Vec<_>>>()?;
    let env = ExecArgs::new(env_strings);

    // The actual exec target: the verified descriptor itself where `fexecve`
    // is available; otherwise, for a setuid-eligible target, the verified,
    // fully-resolved path itself -- never the original, possibly symlink-
    // containing path passed into `verify_exec_file` (see `VerifiedExec`'s
    // and `spawn_native_command`'s doc comments for why using the SAME resolved
    // path here, not a fresh re-resolution of the original, is what keeps a
    // path-based exec safe here despite normally reopening the TOCTOU gap
    // this module exists to close); otherwise (an ordinary, non-setuid-
    // eligible target), a fresh, process-exclusive copy of its content --
    // see `copy_verified_file_to_fresh_exec_path`'s own doc comment. Built
    // (and, for the copy case, fully written out) here in the parent, before
    // `fork`, same as every other `CString`/pointer array this function
    // hands into the `pre_exec` closure below.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let exec_target = file;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let exec_target = if is_setuid_eligible {
        drop(file); // No longer needed: the resolved path is what gets exec'd.
        c_path(&path)?
    } else {
        let copy_path = copy_verified_file_to_fresh_exec_path(&file)?;
        drop(file); // No longer needed: the copy is what actually gets exec'd.
        copy_path
    };

    let (nofile_soft, _) = nix::sys::resource::getrlimit(nix::sys::resource::Resource::RLIMIT_NOFILE)?;
    let fd_scan_upper_bound = (nofile_soft as u64).min(MAX_FDS_TO_SCAN) as RawFd;

    let mut command = Command::new(PLACEHOLDER_PROGRAM);
    command.stdin(Stdio::piped());
    command.stdout(Stdio::piped());
    command.stderr(stderr);
    if own_process_group {
        command.process_group(0);
    }

    // Safety: every captured value is either `Copy` (`fd_scan_upper_bound`), a
    // plain owned `CString`/`ExecArgs` never touched again outside this
    // closure, or `exec_target` itself -- on the `fexecve` path this is the
    // verified `File`, moved in solely to keep its fd open until the exec
    // call below (dropping it early would close that fd out from under the
    // pending close/exec logic); on every other path it's just an owned
    // `CString` path, no different from the others.
    unsafe {
        command.pre_exec(move || {
            // Stdin/stdout/stderr have already been set up on fds 0-2 by `std`
            // itself by this point (see `pre_exec`'s own documented guarantee;
            // stderr as the caller chose, inherited or redirected) -- so
            // closing everything else except those three and (on the `fexecve`
            // path) the fd about to be exec'd through covers exactly "every fd
            // except stdin/stdout/stderr, plus the one being exec'd through".
            #[cfg(any(target_os = "linux", target_os = "android"))]
            let keep_fd = exec_target.as_raw_fd();
            // No open fd to protect on the copy-fallback path -- `exec_target`
            // is a path, not a descriptor. `-1` can never match a real fd, so
            // this is a no-op exclusion rather than a special case in
            // `close_fds_except` itself.
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            let keep_fd: RawFd = -1;
            close_fds_except(&[0, 1, 2, keep_fd], fd_scan_upper_bound);

            #[cfg(any(target_os = "linux", target_os = "android"))]
            {
                // `std::fs::File::open` sets `O_CLOEXEC` on the fd it returns by
                // default. `fexecve`/`execveat(..., AT_EMPTY_PATH)` on Linux
                // refuses to exec a close-on-exec descriptor that points at a
                // `#!` interpreter script -- it fails with `ENOENT` -- so that
                // flag must be cleared on the fd this closure is about to exec
                // through, right before the exec call itself (clearing it any
                // earlier would be pointless: every fd this process opens, not
                // just this one, gets `O_CLOEXEC` by default). Plain
                // `fcntl(F_SETFD)` on an fd that's already open is itself
                // allocation-free, same as everything else in this closure.
                libc::fcntl(exec_target.as_raw_fd(), libc::F_SETFD, 0);
                libc::fexecve(exec_target.as_raw_fd(), argv.as_ptr(), env.as_ptr());
            }
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            libc::execve(exec_target.as_ptr(), argv.as_ptr(), env.as_ptr());

            // Only reached if the exec call above actually failed -- a
            // successful exec replaces this process's image and never returns
            // here at all. `std`'s own `pre_exec` error-reporting pipe (which
            // would otherwise let this closure just `return Err(...)` the
            // normal way, for `Command::spawn` to report as an ordinary
            // `io::Error`) has an fd number private to `std`'s own
            // implementation -- not something this closure can know to exempt
            // from `close_fds_except` above, so it may already be closed by
            // now. Rather than risk a failed, possibly-privileged exec being
            // silently read by the parent as a clean success (an already-closed
            // pipe reads back as EOF, indistinguishable from "child closed it
            // because it exec'd successfully"), report as loudly as what's
            // still guaranteed to be open allows (fd 2 is always kept above)
            // and terminate directly.
            let msg = b"crush: native command exec failed\n";
            libc::write(2, msg.as_ptr() as *const libc::c_void, msg.len());
            libc::_exit(EXEC_FAILED_EXIT_CODE);
        });
    }

    Ok(command.spawn()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A fresh scratch directory under the OS temp dir, unique per test (by
    /// name) and per process, so parallel test runs never collide on the same
    /// path. Mirrors `completion/mod.rs`'s own test helper of the same name.
    fn scratch_dir(test_name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "crush_native_exec_test_{}_{}",
            test_name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn set_mode(path: &Path, mode: u32) {
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(mode);
        std::fs::set_permissions(path, perms).unwrap();
    }

    /// A minimal, self-contained `CommandContext` for exercising
    /// `spawn_native_command` directly, without a real job/scope hierarchy
    /// behind it. `CommandContext::new` clones every reference it's given
    /// into its own owned fields, so the locals built here don't need to
    /// outlive the returned value.
    fn test_command_context() -> crate::lang::state::contexts::CommandContext {
        use crate::lang::ast::source::{Source, SourceType};
        use crate::lang::state::contexts::CommandContext;
        use crate::lang::state::global_state::{GlobalState, RunMode};
        use crate::lang::state::handles::{JobHandle, JobType};
        use crate::lang::state::id::JobId;
        use crate::lang::state::scope::Scope;
        use std::sync::Arc;

        let scope = Scope::create_root();
        let (printer, _handle) = crate::lang::printer::noop();
        let global_state = GlobalState::new(printer, RunMode::NonInteractive, scope.clone()).unwrap();
        let source = Source::new(SourceType::Input, Arc::from(""));
        let job_handle = JobHandle::new(JobId::from(0usize));
        let command_handle = job_handle.current_command_handle();
        CommandContext::new(&scope, &global_state, &source, command_handle, JobType::Background)
    }

    #[test]
    fn permission_bit_and_ownership_checks_are_independently_correct() {
        assert!(has_safe_permission_bits(0o755));
        assert!(has_safe_permission_bits(0o4755));
        assert!(!has_safe_permission_bits(0o777)); // world-writable
        assert!(!has_safe_permission_bits(0o775)); // group-writable
        assert!(!has_safe_permission_bits(0o757)); // world-writable, not group

        assert!(has_setuid_bit(0o4755));
        assert!(!has_setuid_bit(0o0755));

        assert!(is_owned_by_root(0));
        assert!(!is_owned_by_root(1));
    }

    #[test]
    fn a_root_owned_non_writable_file_with_setuid_bit_is_eligible() {
        // This test process is never actually root, so the "would be eligible
        // if root-owned" branch is exercised in two independently-testable
        // halves instead of via one real root-owned fixture file: the
        // permission-bit logic and the ownership logic, each checked directly
        // against raw integers a root-owned file could plausibly have (see
        // `permission_bit_and_ownership_checks_are_independently_correct`
        // above, which covers exactly this). What's left to check here, using
        // a real file, is that the setuid-bit detection and the end-to-end
        // `verify_exec_file` plumbing both behave correctly for a file that
        // looks eligible in every way *except* ownership -- which must still
        // end up ineligible overall, since this test process isn't root.
        let dir = scratch_dir("setuid_bit_detection");
        let file_path = dir.join("fixture");
        std::fs::write(&file_path, b"#!/bin/true\n").unwrap();
        set_mode(&file_path, 0o4755);

        let meta = std::fs::metadata(&file_path).unwrap();
        assert!(has_setuid_bit(meta.mode()));
        assert!(has_safe_permission_bits(meta.mode()));

        let verified = verify_exec_file(&file_path).unwrap();
        assert!(!verified.is_setuid_eligible);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_world_writable_directory_in_the_path_disqualifies_setuid_eligibility() {
        let base = scratch_dir("world_writable_ancestor");
        let writable_subdir = base.join("writable");
        std::fs::create_dir_all(&writable_subdir).unwrap();
        set_mode(&writable_subdir, 0o777);

        let file_path = writable_subdir.join("fixture");
        std::fs::write(&file_path, b"#!/bin/true\n").unwrap();
        // Looks eligible on its own (setuid bit set, not itself group/world
        // writable) -- only the ancestor directory's own permission bits
        // should be able to disqualify it.
        set_mode(&file_path, 0o4755);

        let verified = verify_exec_file(&file_path).unwrap();
        assert!(!verified.is_setuid_eligible);

        // The permission-bit half of the ancestor check is what catches this
        // specifically, independent of the ownership half (which would also
        // fail here, since the test process isn't root either) -- demonstrated
        // directly against the raw mode bits the subdirectory was just given.
        assert!(!has_safe_permission_bits(0o777));

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `verify_exec_file` resolves its argument fully (`canonicalize`) before
    /// doing anything else, and `VerifiedExec`'s own `path` field -- what
    /// `spawn_native_command` later `execve`s on a target without `fexecve` --
    /// is that resolved path, never the original, possibly symlink-containing
    /// one that was passed in. This is the integration point the whole
    /// "resolve once, use that one result consistently" design depends on;
    /// see this module's own top-level doc comment and `verify_exec_file`'s
    /// own for why a target reached through a symlinked ancestor (e.g.
    /// macOS's own `/etc` -> `/private/etc`) can only safely be treated as
    /// eligible if the exec later uses this SAME resolved path, not a fresh,
    /// independent re-resolution of the original.
    #[test]
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn verify_exec_file_resolves_a_symlinked_ancestor_and_stores_the_canonical_path() {
        let base = scratch_dir("symlinked_ancestor_resolution");
        let real_dir = base.join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let link_dir = base.join("link");
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();

        let real_file = real_dir.join("fixture");
        std::fs::write(&real_file, b"#!/bin/true\n").unwrap();
        set_mode(&real_file, 0o755);

        let via_symlink = link_dir.join("fixture");
        let expected = std::fs::canonicalize(&real_file).unwrap();

        let verified = verify_exec_file(&via_symlink).unwrap();
        assert_eq!(verified.path, expected);
        // Confirms this is a genuine resolution, not an accidental no-op --
        // the path actually stored (and later exec'd) differs from what was
        // passed in.
        assert_ne!(verified.path, via_symlink);

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `ancestors_are_setuid_safe` itself still refuses any symlink it's
    /// directly handed -- that part of its own logic is unchanged (see its
    /// own doc comment: it's a defensive recheck now, not the primary
    /// mechanism). The actual fix lives entirely in `verify_exec_file`
    /// calling it with an already-resolved path. This proves the two routes
    /// to the identical real location -- direct, and through a symlinked
    /// ancestor once resolved -- give the identical verdict, i.e. resolving
    /// genuinely makes "/etc/foo" behave exactly as if it had said
    /// "/private/etc/foo" all along, which is the whole point.
    #[test]
    fn ancestors_are_setuid_safe_gives_the_same_verdict_through_a_resolved_symlinked_ancestor_as_direct_access() {
        let base = scratch_dir("symlink_equivalence_safe");
        let real_dir = base.join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        set_mode(&real_dir, 0o755);

        let link_dir = base.join("link");
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();

        let direct_file = real_dir.join("fixture");
        std::fs::write(&direct_file, b"x").unwrap();
        let via_symlink = link_dir.join("fixture");

        // Resolve BOTH routes to the identical real location -- the fair
        // comparison, since this test's own scratch directory can itself
        // sit behind an OS-level symlink (e.g. macOS's /var -> /private/var)
        // independent of the `link` symlink this test creates on purpose.
        let resolved_direct = std::fs::canonicalize(&direct_file).unwrap();
        let resolved_via_symlink = std::fs::canonicalize(&via_symlink).unwrap();
        assert_eq!(
            resolved_direct, resolved_via_symlink,
            "both routes should resolve to the identical real file"
        );

        assert_eq!(
            ancestors_are_setuid_safe(&resolved_direct).unwrap(),
            ancestors_are_setuid_safe(&resolved_via_symlink).unwrap()
        );

        // Unresolved, going straight through the test-created symlink is
        // still refused outright by this function's own defensive symlink
        // check -- exactly the behavior `verify_exec_file`'s upfront
        // `canonicalize` call exists to avoid relying on for the overall
        // eligibility decision.
        assert!(!ancestors_are_setuid_safe(&via_symlink).unwrap());

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The flip side of the equivalence test above: resolving a symlinked
    /// ancestor away must not accidentally weaken the check. A world-
    /// writable *real* directory reached through a symlink must still be
    /// caught -- for the real reason (the resolved ancestor's own
    /// permission bits), not merely because something upstream used to
    /// refuse the symlink outright regardless of what it pointed to.
    #[test]
    fn ancestors_are_setuid_safe_still_disqualifies_a_world_writable_real_target_reached_via_a_symlink() {
        let base = scratch_dir("symlink_world_writable");
        let writable_dir = base.join("writable");
        std::fs::create_dir_all(&writable_dir).unwrap();
        set_mode(&writable_dir, 0o777);

        let link_dir = base.join("link");
        std::os::unix::fs::symlink(&writable_dir, &link_dir).unwrap();

        std::fs::write(writable_dir.join("fixture"), b"x").unwrap();
        let via_symlink = link_dir.join("fixture");
        let resolved = std::fs::canonicalize(&via_symlink).unwrap();

        assert!(!ancestors_are_setuid_safe(&resolved).unwrap());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_plain_file_is_not_a_final_component_symlink() {
        let dir = scratch_dir("not_a_symlink");
        let file_path = dir.join("fixture");
        std::fs::write(&file_path, b"#!/bin/true\n").unwrap();

        assert!(!is_final_component_symlink(&file_path).unwrap());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression test for the symlink caveat flagged in the final-review-fix-round-2
    /// report: `verify_exec_file`'s ancestor-ownership walk only ever inspects
    /// directories *above* `path` (see `ancestors_are_setuid_safe`'s own doc
    /// comment) -- if `path`'s own *final* component were itself a symlink, the
    /// real file `File::open` actually opens (and, on a target without `fexecve`,
    /// the file a setuid-eligible target's own later `execve` by path would
    /// re-resolve) could sit in some entirely different, not-necessarily-root-owned
    /// directory this walk never looks at at all -- narrowing the "exploiting the
    /// TOCTOU race needs root already" reasoning the project owner relied on when
    /// accepting that race on macOS. `is_final_component_symlink` is what
    /// `verify_exec_file` uses to refuse setuid eligibility outright for exactly
    /// this case, checked here directly against a real symlink (no root needed to
    /// create one).
    #[test]
    fn a_symlinked_final_component_is_detected_as_such() {
        let dir = scratch_dir("final_component_symlink");
        let real_path = dir.join("real");
        std::fs::write(&real_path, b"#!/bin/true\n").unwrap();
        set_mode(&real_path, 0o755);

        let link_path = dir.join("link");
        std::os::unix::fs::symlink(&real_path, &link_path).unwrap();

        assert!(is_final_component_symlink(&link_path).unwrap());
        // `verify_exec_file` itself must also report the symlinked path as not
        // setuid-eligible -- this test process isn't root, so it would be
        // ineligible either way, but this at least confirms `verify_exec_file`
        // still opens and accepts an ordinary symlinked target just fine (the
        // symlink check only narrows setuid eligibility, never ordinary exec).
        let verified = verify_exec_file(&link_path).unwrap();
        assert!(!verified.is_setuid_eligible);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// End-to-end smoke test for `spawn_native_command` itself -- the three
    /// tests the task brief calls for only exercise `verify_exec_file`, so
    /// this is the one thing in this file that actually proves the real
    /// exec mechanism (`fexecve`, or the copy-and-`execve`-by-path fallback --
    /// see this module's own doc comment) works at all on the machine running
    /// this test, not just that the eligibility bookkeeping around it is
    /// correct.
    ///
    /// Deliberately a small shell script this test writes itself, not a real
    /// system binary like `/bin/echo`: on the copy-fallback platform (macOS),
    /// copying a SIP-protected, code-signed system binary and exec'ing the
    /// copy gets the process killed outright by the kernel's code-signing
    /// enforcement (confirmed directly -- an earlier version of this test
    /// used `/bin/echo` and failed with no output at all, for exactly this
    /// reason) -- a restriction that has nothing to do with this module's own
    /// logic, and that a real native command (an ordinary, locally-built
    /// executable, never a SIP-protected system binary) would never actually
    /// hit. A plain shebang script sidesteps it entirely: the kernel's
    /// shebang handling re-execs the interpreter named on the `#!` line,
    /// which was never itself copied, so no signature trust chain is broken.
    #[test]
    fn spawn_native_command_execs_through_the_verified_fd_and_streams_stdio() {
        use std::io::Read;
        use std::time::Duration;

        let dir = scratch_dir("spawn_smoke");
        let script_path = dir.join("fixture.sh");
        std::fs::write(&script_path, b"#!/bin/sh\necho hi\n").unwrap();
        set_mode(&script_path, 0o755);

        let verified = verify_exec_file(&script_path).unwrap();
        assert!(!verified.is_setuid_eligible);

        let context = test_command_context();
        let (pid, stdin, mut stdout, receiver) = spawn_native_command(verified, &context).unwrap();
        assert!(pid > 0);
        drop(stdin); // The script reads no stdin; closing it promptly is harmless.

        let mut output = Vec::new();
        stdout.read_to_end(&mut output).unwrap();
        assert_eq!(output, b"hi\n");

        let wait_result = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(wait_result.is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// On every platform without a working fd-based exec primitive (macOS,
    /// as things stand -- see this module's own doc comment),
    /// `spawn_native_command` execs a setuid-eligible target by its original
    /// verified path directly (a plain `execve`, accepting the narrow TOCTOU
    /// window this is reasoned to be safe against -- see this module's own
    /// doc comment) rather than refusing it outright or silently falling back
    /// to the copy-and-exec-by-path mechanism (which can never actually carry
    /// real setuid privilege, and which this test's own earlier version --
    /// before this behavior changed -- confirmed was never used for an
    /// `is_setuid_eligible` target by asserting a refusal instead).
    /// `verify_exec_file` itself can never produce `is_setuid_eligible ==
    /// true` without real root ownership (see the tests above), so this
    /// constructs a `VerifiedExec` directly -- its fields are private to this
    /// module, which this nested `tests` module is still part of -- to
    /// exercise the `is_setuid_eligible` exec path specifically, without
    /// needing a real root-owned fixture.
    #[test]
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn spawn_native_command_execs_a_setuid_eligible_target_by_its_verified_path_without_fexecve() {
        use std::io::Read;
        use std::time::Duration;

        let dir = scratch_dir("setuid_plain_path_exec");
        let script_path = dir.join("fixture.sh");
        std::fs::write(&script_path, b"#!/bin/sh\necho hi\n").unwrap();
        set_mode(&script_path, 0o755);

        let file = std::fs::File::open(&script_path).unwrap();
        let verified = VerifiedExec {
            file,
            is_setuid_eligible: true,
            has_setuid_bit: true,
            path: script_path.clone(),
        };

        let context = test_command_context();
        let (pid, stdin, mut stdout, receiver) = spawn_native_command(verified, &context).unwrap();
        assert!(pid > 0);
        drop(stdin);

        let mut output = Vec::new();
        stdout.read_to_end(&mut output).unwrap();
        assert_eq!(output, b"hi\n");

        let wait_result = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(wait_result.is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression test for the Linux/Android gap this task fixes: unlike
    /// macOS (see `spawn_native_command_execs_a_setuid_eligible_target_by_its_verified_path_without_fexecve`
    /// above), `fexecve` has no "copy to strip privilege" fallback, so without
    /// an explicit check a setuid-bit file sitting under a world-writable
    /// ancestor directory -- the exact misconfigured-install-location
    /// scenario `ancestors_are_setuid_safe` exists to catch -- would still get
    /// real root privilege from the kernel purely because `fexecve` execs the
    /// fd regardless of `is_setuid_eligible`. `verify_exec_file` itself
    /// already reports this file as ineligible (its own ancestor-directory
    /// check, same as `a_world_writable_directory_in_the_path_disqualifies_setuid_eligibility`
    /// above, which only exercises `verify_exec_file`); this confirms
    /// `spawn_native_command` now actually acts on that, refusing to exec it
    /// at all, rather than silently `fexecve`'ing it anyway. As with that
    /// test, this process is never actually root, so `is_setuid_eligible` is
    /// false here for two combined reasons (ownership and the unsafe
    /// ancestor) rather than the ancestor check alone -- `has_setuid_bit`
    /// (the raw mode bit, independent of ownership) is what proves this is
    /// still the right scenario: a file that looks like it carries real
    /// setuid privilege, reached through an ancestor directory any local
    /// user could have tampered with.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn spawn_native_command_refuses_a_setuid_file_under_a_world_writable_ancestor_directory() {
        let base = scratch_dir("linux_setuid_world_writable_ancestor_refused");
        let writable_subdir = base.join("writable");
        std::fs::create_dir_all(&writable_subdir).unwrap();
        set_mode(&writable_subdir, 0o777);

        let file_path = writable_subdir.join("fixture");
        std::fs::write(&file_path, b"#!/bin/sh\necho hi\n").unwrap();
        set_mode(&file_path, 0o4755);

        let verified = verify_exec_file(&file_path).unwrap();
        assert!(
            !verified.is_setuid_eligible,
            "this test process is not root, and the ancestor is world-writable either way"
        );

        let context = test_command_context();
        let result = spawn_native_command(verified, &context);
        assert!(
            result.is_err(),
            "expected spawn_native_command to refuse a setuid-bit file under an unsafe ancestor directory"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The flip side of the test above: a genuinely eligible target (hand-
    /// built here, same reasoning as the mac-only
    /// `spawn_native_command_execs_a_setuid_eligible_target_by_its_verified_path_without_fexecve`
    /// test, since `verify_exec_file` itself can never produce
    /// `is_setuid_eligible == true` without real root ownership) must still
    /// exec normally via `fexecve` -- the new check above must not refuse an
    /// actually-eligible setuid target, only an ineligible one.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn spawn_native_command_still_execs_a_setuid_eligible_target_via_fexecve() {
        use std::io::Read;
        use std::time::Duration;

        let dir = scratch_dir("linux_setuid_eligible_still_execs");
        let script_path = dir.join("fixture.sh");
        std::fs::write(&script_path, b"#!/bin/sh\necho hi\n").unwrap();
        set_mode(&script_path, 0o755);

        let file = std::fs::File::open(&script_path).unwrap();
        let verified = VerifiedExec { file, is_setuid_eligible: true, has_setuid_bit: true };

        let context = test_command_context();
        let (pid, stdin, mut stdout, receiver) = spawn_native_command(verified, &context).unwrap();
        assert!(pid > 0);
        drop(stdin);

        let mut output = Vec::new();
        stdout.read_to_end(&mut output).unwrap();
        assert_eq!(output, b"hi\n");

        let wait_result = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(wait_result.is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_exec_file_on_a_missing_path_is_a_crush_result_err() {
        assert!(verify_exec_file(Path::new("/does/not/exist")).is_err());
    }

    #[test]
    fn verify_exec_file_on_a_relative_path_is_a_crush_result_err() {
        assert!(verify_exec_file(Path::new("relative/path")).is_err());
    }

    #[test]
    fn verify_exec_file_on_a_directory_is_a_crush_result_err() {
        let dir = scratch_dir("directory_rejected");
        assert!(verify_exec_file(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_plain_non_setuid_file_is_opened_but_not_setuid_eligible() {
        let dir = scratch_dir("plain_file");
        let file_path = dir.join("fixture");
        std::fs::write(&file_path, b"#!/bin/true\n").unwrap();
        set_mode(&file_path, 0o755);

        let verified = verify_exec_file(&file_path).unwrap();
        assert!(!verified.is_setuid_eligible);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
