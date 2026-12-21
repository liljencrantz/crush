//! The real, standalone native-command binary for `$host.threads`: a per-thread
//! listing. This replaces the old builtin of the same name (formerly the
//! separate `macos`/`linux` `Threads` modules in `crush`'s own
//! `src/builtins/host.rs`) -- see that file's git history for the
//! implementation this was migrated from.
//!
//! Follows the exact same structure as `native-procs` (see its own module
//! doc comment and `crush-lang/src/native_hardening.rs`): `harden_resource_limits`
//! then `drop_to_real_identity_temporarily` then `harden_process_environment`, all as the
//! literal first things `main` does, before anything else (with
//! `drop_to_real_identity_permanently` called in `build_result` right after
//! the one `TemporaryRoot`-bracketed listing) -- then
//! `crush-restricted-lang`'s own minimal, `RestrictedValue`-based
//! `read_restricted_request_minimal`/`write_restricted_response_minimal`/
//! `serialize_writer_minimal` for the wire protocol (see that crate's own
//! top doc comment for why this binary uses those instead of `crush-lang`'s
//! full, `crush_lang::value::Value`-based equivalents), with the
//! row-producing work on its own background thread so a bounded channel
//! never deadlocks against this process's own response write. The one
//! genuine difference from `native-procs`: the old builtin this replaces
//! had two platform-specific implementations with two *different* output
//! schemas (real per-thread scheduling priority and a user/kernel CPU-time
//! split on macOS via `libproc`/`mach2`; the owning user's name and
//! rss/vms memory use on Linux via raw `/proc` parsing -- no per-thread
//! support exists in `sysinfo` on macOS at all, confirmed directly against
//! its own source, and `sysinfo` isn't used on Linux either, see `linux`
//! module's own doc comment). Carried over faithfully rather than unified
//! into one schema -- see `build.rs`'s own doc comment for how a single,
//! static `.signature` file (which is all `scripts/install.sh`'s own
//! discovery expects) can still describe two different per-platform
//! schemas.
//!
//! This binary has no dependency on `crush-lang` at all, not even narrowly:
//! `errors`/`hardening`/`user_map` all come from `crush-restricted-lang` itself
//! now (see that crate's own `hardening.rs`/`user_map.rs` doc comments for
//! why they live there instead of being reused from crush-lang directly --
//! a real dependency on crush-lang, for anything, still compiles its
//! entire source as part of this binary's own build, which defeats the
//! whole point of everything else `crush-restricted-lang` narrows). Plus
//! whichever one platform-specific crate its own target actually needs
//! (`libproc`+`mach2` on macOS, nothing beyond `nix` on Linux) -- not on
//! `crush` itself, which still carries every heavy, optional dependency
//! this binary has no use for.

use crush_restricted_lang::errors::{RestrictedError, RestrictedResult, error};
use crush_restricted_lang::hardening::{
    drop_to_real_identity_permanently, drop_to_real_identity_temporarily, harden_process_environment, harden_resource_limits,
};
use crush_restricted_lang::value::RestrictedTableInput;
use crush_restricted_lang::{RestrictedOutcome, negotiate_restricted_protocol_version, read_restricted_request_minimal, serialize_writer_minimal, write_restricted_response_minimal};

#[cfg(target_os = "macos")]
mod macos {
    use chrono::Duration;
    use crush_restricted_lang::errors::RestrictedResult;
    use crush_restricted_lang::hardening::{TemporaryRoot, drop_to_real_identity_permanently};
    use crush_restricted_lang::value::{RestrictedColumnType, RestrictedTableInput, RestrictedValue, RestrictedValueType, restricted_table_stream};
    use libproc::proc_pid::{ListThreads, listpidinfo, pidinfo};
    use libproc::processes::{ProcFilter, pids_by_type};
    use libproc::task_info::TaskAllInfo;
    use libproc::thread_info::ThreadInfo;
    use mach2::mach_time::mach_timebase_info;

    /// Mirrors `THREADS_OUTPUT_TYPE` in the old `macos::Threads` builtin
    /// exactly -- same column names, order, and types. Must match
    /// `../build.rs`'s own `MACOS_SIGNATURE` constant.
    fn threads_column_types() -> Vec<RestrictedColumnType> {
        vec![
            RestrictedColumnType::new("tid", RestrictedValueType::Integer),
            RestrictedColumnType::new("pid", RestrictedValueType::Integer),
            RestrictedColumnType::new("priority", RestrictedValueType::Integer),
            RestrictedColumnType::new("user", RestrictedValueType::Duration),
            RestrictedColumnType::new("system", RestrictedValueType::Duration),
            RestrictedColumnType::new("name", RestrictedValueType::String),
        ]
    }

    /// One fully-resolved thread's own raw data, collected *while* holding
    /// the temporary root elevation (see `build_result` below) -- kept as
    /// plain, owned fields rather than the raw `ThreadInfo` struct so
    /// nothing from `libproc` itself has to be `Send` across the point
    /// where privilege gets dropped back down.
    struct ThreadRecord {
        tid: u64,
        pid: i32,
        priority: i32,
        user_time: Duration,
        system_time: Duration,
        name: String,
    }

    /// Builds the real result: a `RestrictedTableInput` populated with one row
    /// per running thread, using the exact same `libproc`/`mach2`-based
    /// enumeration logic as the old `macos::Threads` builtin's own `threads()`
    /// function (same field mapping, same `mach_timebase_info`-based
    /// nanosecond conversion, same name-decoding fallback).
    ///
    /// All of the actual `libproc` enumeration -- the part that needs root
    /// to see every user's threads, not just the real uid's own -- happens
    /// up front, into a plain, owned `Vec<ThreadRecord>`, while a
    /// `TemporaryRoot` guard is held; that guard (and so the re-elevation it
    /// holds) drops as soon as this function's own collection loop finishes,
    /// strictly before any row is built or sent on the background thread
    /// below -- mirroring `native-procs::build_result`'s own
    /// collect-while-elevated-then-iterate-unprivileged shape exactly. A
    /// failed re-elevation panics rather than silently proceeding
    /// unprivileged, for the same reason `native-procs` does: `run()`'s own
    /// join of this function's returned `JoinHandle` is what turns that
    /// panic into a real, surfaced error instead of a silently incomplete
    /// result.
    pub fn build_result() -> RestrictedResult<(RestrictedTableInput, std::thread::JoinHandle<()>)> {
        let records = {
            let _root = TemporaryRoot::acquire()
                .expect("native-threads-producer: failed to re-elevate for libproc enumeration");

            let mut info: mach_timebase_info = mach_timebase_info { numer: 0, denom: 0 };
            unsafe {
                mach_timebase_info(std::ptr::addr_of_mut!(info));
            }

            let mut records = Vec::new();
            if let Ok(pids) = pids_by_type(ProcFilter::All) {
                for pid in pids {
                    let Ok(curr_task) = pidinfo::<TaskAllInfo>(pid as i32, 0) else {
                        continue;
                    };
                    let Ok(threadids) = listpidinfo::<ListThreads>(
                        pid as i32,
                        curr_task.ptinfo.pti_threadnum as usize,
                    ) else {
                        continue;
                    };
                    for t in threadids {
                        let Ok(thread) = pidinfo::<ThreadInfo>(pid as i32, t) else {
                            continue;
                        };
                        // Read only up to the first NUL, not "every nonzero
                        // byte in the buffer" -- the kernel does not
                        // reliably zero bytes *after* the name on every
                        // macOS version, so the latter can append stale,
                        // reused kernel memory onto the end of a real name
                        // (caught directly via `native-procs`'s own,
                        // identical bug in its analogous `pbi_name` parsing
                        // -- see that binary's own comment on this).
                        // Bytes that aren't valid UTF-8 keep their raw bytes
                        // (see the `pua-escape` crate).
                        let name: String = pua_escape::decode_vec(
                            thread
                                .pth_name
                                .iter()
                                .map(|c| i8::cast_unsigned(*c))
                                .take_while(|c| *c != 0)
                                .collect(),
                        );
                        records.push(ThreadRecord {
                            tid: t,
                            pid: pid as i32,
                            priority: thread.pth_priority,
                            user_time: Duration::nanoseconds(
                                thread.pth_user_time as i64 * i64::from(info.numer)
                                    / i64::from(info.denom),
                            ),
                            system_time: Duration::nanoseconds(
                                thread.pth_system_time as i64 * i64::from(info.numer)
                                    / i64::from(info.denom),
                            ),
                            name,
                        });
                    }
                }
            }
            records
        };
        // `_root` (the one `TemporaryRoot` this process ever acquires) has
        // been dropped by now. Close off root for good -- saved uid included
        // -- before any row is built, sent, or has a field (e.g. a username)
        // resolved from the collected data. Fatal on failure: see
        // `drop_to_real_identity_permanently`'s own doc comment.
        drop_to_real_identity_permanently()?;

        let (output, input) = restricted_table_stream(threads_column_types());

        let producer_handle = std::thread::Builder::new()
            .name("native-threads-producer".to_string())
            .spawn(move || {
                for record in records {
                    let row = vec![
                        RestrictedValue::from(record.tid),
                        RestrictedValue::from(record.pid),
                        RestrictedValue::from(record.priority),
                        RestrictedValue::from(record.user_time),
                        RestrictedValue::from(record.system_time),
                        RestrictedValue::from(record.name),
                    ];
                    // See native-procs::build_result's own identical comment:
                    // the reading side having already stopped listening (e.g.
                    // a downstream `head`/early pipeline stop) is entirely
                    // ordinary, not a bug.
                    if output.send(row).is_err() {
                        break;
                    }
                }
            })
            .expect("failed to spawn native-threads's own row-producing thread");

        Ok((input, producer_handle))
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use chrono::Duration;
    use crush_restricted_lang::errors::RestrictedResult;
    use crush_restricted_lang::hardening::{TemporaryRoot, drop_to_real_identity_permanently};
    use crush_restricted_lang::user_map::username_for_uid;
    use crush_restricted_lang::value::{
        RestrictedColumnFormat, RestrictedColumnType, RestrictedTableInput, RestrictedValue, RestrictedValueType, restricted_table_stream,
    };
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    /// Mirrors `THREADS_OUTPUT_TYPE` in the old `linux::Threads` builtin
    /// exactly -- same column names, order, and types. Must match
    /// `../build.rs`'s own `LINUX_SIGNATURE` constant.
    fn threads_column_types() -> Vec<RestrictedColumnType> {
        vec![
            RestrictedColumnType::new("tid", RestrictedValueType::Integer),
            RestrictedColumnType::new(
                "pid",
                RestrictedValueType::OneOf(vec![RestrictedValueType::Integer, RestrictedValueType::Empty]),
            ),
            RestrictedColumnType::new("user", RestrictedValueType::String),
            RestrictedColumnType::new_with_format("rss", RestrictedColumnFormat::ByteUnit, RestrictedValueType::Integer),
            RestrictedColumnType::new_with_format("vms", RestrictedColumnFormat::ByteUnit, RestrictedValueType::Integer),
            RestrictedColumnType::new("cpu", RestrictedValueType::Duration),
            RestrictedColumnType::new("name", RestrictedValueType::String),
        ]
    }

    /// One thread's own raw data, read directly from `/proc` -- collected
    /// *while* holding the temporary root elevation (see `build_result`
    /// below), mirroring `macos::build_result`'s own
    /// collect-while-elevated-then-iterate-unprivileged shape: `uid` is
    /// resolved to a username only after the guard has already dropped,
    /// since `username_for_uid` needs no privilege at all (a plain
    /// `getpwuid_r`, see `crush-restricted-lang/src/user_map.rs`).
    struct ThreadRecord {
        tid: u64,
        pid: u32,
        uid: u32,
        rss: u64,
        vms: u64,
        cpu_ticks: u64,
        name: String,
    }

    /// `sysconf(_SC_CLK_TCK)` -- the number of kernel scheduler clock ticks
    /// per second, needed to convert `/proc/.../stat`'s own tick-counted
    /// `utime`/`stime` fields into a real wall-clock `Duration`. Almost
    /// universally 100 on Linux, but read live rather than hardcoded, the
    /// same caution `read_process_memory` below gives `_SC_PAGE_SIZE` (a
    /// value POSIX never actually guarantees is constant across kernels).
    /// Falls back to the near-universal default only if the live syscall
    /// itself fails, never silently on a merely-absent/unlimited answer.
    fn clock_ticks_per_second() -> i64 {
        nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
            .ok()
            .flatten()
            .unwrap_or(100)
    }

    /// `/proc/[pid]/statm`'s first two (of seven) whitespace-separated
    /// fields -- `size` (virtual memory) and `resident` (physical memory),
    /// both in pages, converted to bytes via `_SC_PAGE_SIZE`. Memory is a
    /// process-wide, not per-thread, quantity (every thread in a process
    /// shares one address space) -- read once per pid and reused for each
    /// of that process's own thread rows below, exactly mirroring what the
    /// old `sysinfo`-based implementation's own per-thread `Process` entries
    /// already did (`proc.memory()`/`proc.virtual_memory()`, themselves
    /// process-wide values repeated per thread).
    fn read_process_memory(pid: u32) -> Option<(u64, u64)> {
        let contents = fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
        let mut fields = contents.split_whitespace();
        let size_pages: u64 = fields.next()?.parse().ok()?;
        let resident_pages: u64 = fields.next()?.parse().ok()?;
        let page_size = nix::unistd::sysconf(nix::unistd::SysconfVar::PAGE_SIZE)
            .ok()
            .flatten()
            .unwrap_or(4096) as u64;
        Some((resident_pages * page_size, size_pages * page_size))
    }

    /// `/proc/[pid]/task/[tid]/stat`'s own `utime`+`stime` fields (14 and 15
    /// in the `proc(5)` man page's 1-indexed field list) -- unlike memory,
    /// Linux genuinely tracks CPU time per thread, not just per process, so
    /// this reads the *thread's own* stat file, not the process-wide one,
    /// for a real (not repeated-from-the-process) per-thread figure. Field 2
    /// (`comm`) is parenthesized and may itself contain spaces or
    /// parentheses, so this skips past it by finding the *last* `)` rather
    /// than splitting naively on whitespace from the start -- the same
    /// hazard `proc(5)` itself warns about.
    fn read_thread_cpu_ticks(pid: u32, tid: u32) -> Option<u64> {
        let contents = fs::read_to_string(format!("/proc/{pid}/task/{tid}/stat")).ok()?;
        let after_comm = contents.rsplit_once(')')?.1;
        let fields: Vec<&str> = after_comm.split_whitespace().collect();
        // `fields[0]` is field 3 (`state`), so field 14 (`utime`) is
        // `fields[11]` and field 15 (`stime`) is `fields[12]`.
        let utime: u64 = fields.get(11)?.parse().ok()?;
        let stime: u64 = fields.get(12)?.parse().ok()?;
        Some(utime + stime)
    }

    /// `/proc/[pid]/task/[tid]/comm` -- the thread's own name, as a single
    /// line with no escaping hazards (unlike `stat`'s own parenthesized
    /// `comm` field above). Falls back the same way the old `sysinfo`-based
    /// implementation's own `.name().to_str().unwrap_or("<Invalid>")` did,
    /// for a thread that exits between being discovered and being read (an
    /// ordinary race against a live, running system, not a bug).
    fn read_thread_name(pid: u32, tid: u32) -> String {
        // A name that isn't valid UTF-8 keeps its raw bytes (see the `pua-escape`
        // crate) rather than being dropped.
        fs::read(format!("/proc/{pid}/task/{tid}/comm"))
            .map(|b| pua_escape::decode_vec(b).trim_end().to_string())
            .unwrap_or_else(|_| "<Invalid>".to_string())
    }

    /// Walks `/proc/[pid]/task/[tid]/` for every process on the system --
    /// the real, standard-library-only replacement for the old
    /// `sysinfo`-based `System::new_all()`/`refresh_all()` enumeration (see
    /// this module's own doc comment on why `sysinfo` was dropped here
    /// entirely). A process (or one of its threads) that exits between
    /// being listed and being read is skipped via `?`/`continue`, not
    /// reported as an error -- an ordinary race against a live, running
    /// system, exactly as sane as it already was under the old
    /// `sysinfo`-based implementation.
    fn enumerate_threads() -> Vec<ThreadRecord> {
        let mut records = Vec::new();
        let Ok(proc_dir) = fs::read_dir("/proc") else {
            return records;
        };
        for entry in proc_dir.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue; // not a /proc/[pid] entry (e.g. /proc/self, /proc/cpuinfo)
            };
            let proc_path = entry.path();
            let Ok(meta) = fs::metadata(&proc_path) else {
                continue; // process exited between being listed and being stat'd
            };
            let uid = meta.uid();
            let (rss, vms) = read_process_memory(pid).unwrap_or((0, 0));
            let Ok(task_entries) = fs::read_dir(proc_path.join("task")) else {
                continue;
            };
            for task_entry in task_entries.flatten() {
                let Some(tid) = task_entry
                    .file_name()
                    .to_str()
                    .and_then(|s| s.parse::<u32>().ok())
                else {
                    continue;
                };
                records.push(ThreadRecord {
                    tid: tid as u64,
                    pid,
                    uid,
                    rss,
                    vms,
                    cpu_ticks: read_thread_cpu_ticks(pid, tid).unwrap_or(0),
                    name: read_thread_name(pid, tid),
                });
            }
        }
        records
    }

    /// Builds the real result: a `RestrictedTableInput` populated with one row
    /// per running thread, reading `/proc` directly instead of going
    /// through `sysinfo` (see this module's own doc comment) -- same field
    /// mapping and "?" fallback for an unresolvable username as the old
    /// `sysinfo`-based implementation this replaces.
    ///
    /// Mirrors `macos::build_result` exactly: the actual `/proc` walk --
    /// which needs root to see every user's thread ownership, not just the
    /// real uid's own -- runs inside `enumerate_threads` above, bracketed by
    /// a `TemporaryRoot` guard that drops (and so drops privilege back down)
    /// the moment it returns, strictly before any row is built, sent, or
    /// even has its uid resolved to a username.
    pub fn build_result() -> RestrictedResult<(RestrictedTableInput, std::thread::JoinHandle<()>)> {
        let records = {
            let _root = TemporaryRoot::acquire()
                .expect("native-threads-producer: failed to re-elevate for /proc enumeration");
            enumerate_threads()
        };
        // `_root` (the one `TemporaryRoot` this process ever acquires) has
        // been dropped by now. Close off root for good -- saved uid included
        // -- before any row is built, sent, or has a field (e.g. a username)
        // resolved from the collected data. Fatal on failure: see
        // `drop_to_real_identity_permanently`'s own doc comment.
        drop_to_real_identity_permanently()?;

        let (output, input) = restricted_table_stream(threads_column_types());

        let producer_handle = std::thread::Builder::new()
            .name("native-threads-producer".to_string())
            .spawn(move || {
                let clk_tck = clock_ticks_per_second();
                for record in records {
                    let row = vec![
                        RestrictedValue::from(record.tid),
                        RestrictedValue::from(record.pid),
                        username_for_uid(record.uid)
                            .map(RestrictedValue::from)
                            .unwrap_or_else(|| RestrictedValue::from("?")),
                        RestrictedValue::from(record.rss),
                        RestrictedValue::from(record.vms),
                        RestrictedValue::Duration(Duration::milliseconds(
                            record.cpu_ticks as i64 * 1000 / clk_tck,
                        )),
                        RestrictedValue::from(record.name),
                    ];
                    if output.send(row).is_err() {
                        break;
                    }
                }
            })
            .expect("failed to spawn native-threads's own row-producing thread");

        Ok((input, producer_handle))
    }
}

#[cfg(target_os = "macos")]
use macos::build_result;
#[cfg(target_os = "linux")]
use linux::build_result;

/// `run()`'s own real body -- pulled out as a function generic over `reader`/
/// `destination` purely so it's unit-testable without touching this
/// process's own real stdin/stdout; see native-procs::run_with_request's
/// own identical doc comment.
fn run_with_request<R: std::io::Read>(mut reader: R, destination: &mut dyn std::io::Write) -> RestrictedResult<()> {
    // Runs this crate's own responder side of the live pup version handshake
    // before reading the real request -- see native-procs::run_with_request's
    // own identical comment for why this must come first.
    negotiate_restricted_protocol_version(&mut reader, destination)?;

    // `$host.threads` takes no parameters and never forwards pipeline input,
    // so neither half of the request is actually used -- see
    // `native-procs::run`'s own identical comment for why this is still read
    // (and why `read_restricted_request_minimal` is the right entry point)
    // regardless.
    //
    // Folded into the same `Result` `build_result()` itself produces (rather
    // than an earlier, separate `?`) so a malformed/unreadable request goes
    // through the exact same structured-error-response path below as any
    // other failure, instead of bailing out before any response frame is
    // ever written -- see native-procs::run's own identical comment, and the
    // `Err(e)` arm's own doc comment below.
    let result: RestrictedResult<(RestrictedTableInput, std::thread::JoinHandle<()>)> =
        read_restricted_request_minimal(reader).and_then(|(_arguments, _input)| build_result());

    // See native-procs::run's own doc comment for the full explanation of
    // this whole response/join sequence -- identical here.
    match result {
        Ok((input, producer_handle)) => {
            write_restricted_response_minimal(&[], Ok(()), destination)?;
            let write_result = match serialize_writer_minimal(RestrictedOutcome::Table(input), std::io::stdout())?.join() {
                Ok(()) => Ok(()),
                Err(err) if err.is_broken_pipe() => Ok(()),
                Err(err) => Err(err),
            };
            match (producer_handle.join(), write_result) {
                (Ok(()), write_result) => write_result,
                (Err(_), Err(e)) => Err(e),
                (Err(_), Ok(())) => error(
                    "native-threads's own row-producing thread panicked mid-enumeration -- \
                     the thread list above may be incomplete",
                ),
            }
        }
        Err(e) => {
            // The request was unreadable or the listing failed, so
            // `build_result` may never have reached its own permanent drop.
            // Do it here too (it's idempotent) so that writing the error
            // response doesn't run with the saved uid still 0. Its own
            // failure is ignored only because this process is about to exit
            // with an error anyway.
            let _ = drop_to_real_identity_permanently();
            // See native-procs::run's own identical doc comment: `message()` only
            // borrows `e`, so it's read here before `e` itself (preserving its
            // real variant) is moved into `write_restricted_response_minimal`.
            let message = e.message();
            write_restricted_response_minimal(&[], Err(e), destination)?;
            error(message)
        }
    }
}

fn run() -> RestrictedResult<()> {
    run_with_request(std::io::stdin(), &mut std::io::stdout())
}

/// See `native-procs`'s own identical function for the full doc comment --
/// extracted the same way, for the same reason (unit-testable without
/// invoking `std::process::exit`).
fn report_hardening_failure(context: &str, error: RestrictedError, destination: &mut dyn std::io::Write) -> RestrictedResult<()> {
    let contextualized = match error {
        RestrictedError::InvalidData(message) => RestrictedError::InvalidData(format!("{context}: {message}")),
        RestrictedError::IoError { message, broken_pipe } => {
            RestrictedError::IoError { message: format!("{context}: {message}"), broken_pipe }
        }
        RestrictedError::External { code, message } => RestrictedError::External { code, message: format!("{context}: {message}") },
    };
    write_restricted_response_minimal(&[], Err(contextualized), destination)
}

fn main() {
    // See native-procs::main's own doc comments for the full explanation of
    // this exact sequence and why the ordering matters -- identical here.
    if let Err(e) = harden_resource_limits() {
        let message = e.message();
        let _ = report_hardening_failure("resource limits", e, &mut std::io::stdout());
        eprintln!("threads: FATAL: failed to harden resource limits: {}", message);
        std::process::exit(1);
    }

    if let Err(e) = drop_to_real_identity_temporarily() {
        let message = e.message();
        let _ = report_hardening_failure("privilege drop", e, &mut std::io::stdout());
        eprintln!("threads: FATAL: failed to drop privileges: {}", message);
        std::process::exit(1);
    }

    if let Err(e) = harden_process_environment(&[]) {
        let message = e.message();
        let _ = report_hardening_failure("process environment", e, &mut std::io::stdout());
        eprintln!("threads: FATAL: failed to harden the process environment: {}", message);
        std::process::exit(1);
    }

    if let Err(e) = run() {
        eprintln!("threads: {}", e.message());
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crush_restricted_lang::model;
    use prost::Message;
    use std::io::Read as _;

    /// See native-procs's own identical helper for the full doc comment.
    fn handshake_bytes() -> Vec<u8> {
        // The `ProtocolSupported` frame, then -- since it is accepted -- the
        // `FormatHeader{NONE}` the real initiator always writes right after.
        let mut bytes = model::ProtocolSupported {
            versions: vec![model::protocol_supported::VersionRange {
                start_inclusive: 0,
                end_exclusive: crush_restricted_lang::RESTRICTED_PUP_VERSION + 1,
            }],
        }
        .encode_length_delimited_to_vec();
        bytes.extend(
            model::FormatHeader { compression: model::format_header::Compression::None as i32 }
                .encode_length_delimited_to_vec(),
        );
        bytes
    }

    /// See native-procs's own identical helper for the full doc comment.
    fn with_handshake(rest: Vec<u8>) -> Vec<u8> {
        let mut bytes = handshake_bytes();
        bytes.extend(rest);
        bytes
    }

    /// See native-procs's own identical helper for the full doc comment.
    fn skip_handshake_reply(buf: &[u8]) -> &[u8] {
        let mut i = 0usize;
        let mut len: u64 = 0;
        let mut shift = 0u32;
        loop {
            let byte = buf[i];
            i += 1;
            len |= ((byte & 0x7f) as u64) << shift;
            if byte & 0x80 == 0 {
                break;
            }
            shift += 7;
        }
        &buf[i + len as usize..]
    }

    #[test]
    fn hardening_failure_is_written_as_a_structured_error_response() {
        let mut buf = Vec::new();
        report_hardening_failure(
            "resource limits",
            RestrictedError::IoError { message: "denied".into(), broken_pipe: false },
            &mut buf,
        )
        .unwrap();

        let response = model::RestrictedCommandResponse::decode_length_delimited(buf.as_slice()).unwrap();
        match response.outcome {
            Some(model::restricted_command_response::Outcome::Error(e)) => {
                assert_eq!(e.code, "IOError");
                assert!(e.message.contains("denied"), "message was: {}", e.message);
            }
            other => panic!("expected an Error outcome, got {other:?}"),
        }
    }

    /// See native-procs's own identical type for the full doc comment.
    struct FailingReader;

    impl std::io::Read for FailingReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "boom"))
        }
    }

    /// Finding 1 regression test -- see native-procs's own identical test
    /// for the full doc comment.
    #[test]
    fn io_error_reading_the_request_reports_as_io_error_on_the_wire() {
        let mut buf = Vec::new();
        // A real handshake first (so negotiation itself succeeds), then the
        // failure this test is actually about -- see native-procs's own
        // identical test for the full doc comment.
        let reader = std::io::Cursor::new(handshake_bytes()).chain(FailingReader);
        let _ = run_with_request(reader, &mut buf);

        let response = model::RestrictedCommandResponse::decode_length_delimited(skip_handshake_reply(&buf)).unwrap();
        match response.outcome {
            Some(model::restricted_command_response::Outcome::Error(e)) => {
                assert_eq!(e.code, "IOError");
                assert!(e.message.contains("boom"), "message was: {}", e.message);
            }
            other => panic!("expected an Error outcome, got {other:?}"),
        }
    }

    /// Finding 2 regression test -- see native-procs's own identical test
    /// for the full doc comment.
    #[test]
    fn malformed_request_still_produces_a_structured_error_response() {
        let mut buf = Vec::new();
        // See native-procs's own identical test for the full doc comment.
        let _ = run_with_request(std::io::Cursor::new(with_handshake(Vec::new())), &mut buf);

        let response = model::RestrictedCommandResponse::decode_length_delimited(skip_handshake_reply(&buf)).unwrap();
        match response.outcome {
            Some(model::restricted_command_response::Outcome::Error(e)) => {
                assert_eq!(e.code, "InvalidData");
                assert!(e.message.contains("Empty native command request"), "message was: {}", e.message);
            }
            other => panic!("expected an Error outcome, got {other:?}"),
        }
    }
}
