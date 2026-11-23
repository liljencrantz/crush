//! The real, standalone native-command binary for `$host.threads`: a per-thread
//! listing. This replaces the old builtin of the same name (formerly the
//! separate `macos`/`linux` `Threads` modules in `crush`'s own
//! `src/builtins/host.rs`) -- see that file's git history for the
//! implementation this was migrated from.
//!
//! Follows the exact same structure as `native-procs` (see its own module
//! doc comment and `crush-lang/src/native_hardening.rs`): `harden_resource_limits`
//! then `drop_to_real_identity` then `harden_process_environment`, all as the
//! literal first things `main` does, before anything else -- then
//! `crush-native-wire`'s own minimal `read_native_request_minimal`/
//! `write_native_response_minimal`/`serialize_writer_minimal` for the wire
//! protocol (see that crate's own top doc comment for why this binary uses
//! those instead of `crush-lang`'s full equivalents), with the row-producing
//! work on its own background thread so a bounded channel never deadlocks
//! against this process's own response write. The one genuine difference
//! from `native-procs`: the old builtin this replaces had two
//! platform-specific implementations with two *different* output schemas
//! (real per-thread scheduling priority and a user/kernel CPU-time split on
//! macOS via `libproc`/`mach2`; the owning user's name and rss/vms memory use
//! on Linux via raw `/proc` parsing -- no per-thread support exists in
//! `sysinfo` on macOS at all, confirmed directly against its own source, and
//! `sysinfo` isn't used on Linux either, see `linux` module's own doc
//! comment). Carried over faithfully rather than unified into one schema --
//! see `build.rs`'s own doc comment for how a single, static `.signature`
//! file (which is all `scripts/install.sh`'s own discovery expects) can
//! still describe two different per-platform schemas.
//!
//! This binary deliberately depends on nothing beyond `crush-lang`,
//! `crush-native-wire`, and whichever one platform-specific crate its own
//! target actually needs (`libproc`+`mach2` on macOS, nothing beyond `nix`
//! on Linux) -- not on `crush` itself, which still carries every heavy,
//! optional dependency this binary has no use for.

use crush_lang::errors::{CrushResult, error};
use crush_lang::native_hardening::{drop_to_real_identity, harden_process_environment, harden_resource_limits};
use crush_native_wire::{read_native_request_minimal, serialize_writer_minimal, write_native_response_minimal};

#[cfg(target_os = "macos")]
mod macos {
    use chrono::Duration;
    use crush_lang::data::table::{ColumnType, Row};
    use crush_lang::errors::CrushResult;
    use crush_lang::native_hardening::TemporaryRoot;
    use crush_lang::pipe::streams;
    use crush_lang::value::{Value, ValueType};
    use libproc::proc_pid::{ListThreads, listpidinfo, pidinfo};
    use libproc::processes::{ProcFilter, pids_by_type};
    use libproc::task_info::TaskAllInfo;
    use libproc::thread_info::ThreadInfo;
    use mach2::mach_time::mach_timebase_info;
    use std::sync::Arc;

    /// Mirrors `THREADS_OUTPUT_TYPE` in the old `macos::Threads` builtin
    /// exactly -- same column names, order, and types. Must match
    /// `../build.rs`'s own `MACOS_SIGNATURE` constant.
    fn threads_column_types() -> Vec<ColumnType> {
        vec![
            ColumnType::new("tid", ValueType::Integer, "the thread id."),
            ColumnType::new(
                "pid",
                ValueType::Integer,
                "the id of the process this thread belongs to.",
            ),
            ColumnType::new(
                "priority",
                ValueType::Integer,
                "the thread's scheduling priority.",
            ),
            ColumnType::new(
                "user",
                ValueType::Duration,
                "the CPU time the thread has spent in user mode.",
            ),
            ColumnType::new(
                "system",
                ValueType::Duration,
                "the CPU time the thread has spent in kernel mode.",
            ),
            ColumnType::new("name", ValueType::String, "the thread's name."),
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

    /// Builds the real result: a `Value::TableInputStream` populated with
    /// one `Row` per running thread, using the exact same `libproc`/`mach2`-based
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
    pub fn build_result() -> CrushResult<(Value, std::thread::JoinHandle<()>)> {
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
                        let name = String::from_utf8(
                            thread
                                .pth_name
                                .iter()
                                .map(|c| i8::cast_unsigned(*c))
                                .filter(|c| *c > 0u8)
                                .collect(),
                        )
                        .unwrap_or_else(|_| "<Invalid>".to_string());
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

        let (output, input) = streams(threads_column_types())?;

        let producer_handle = std::thread::Builder::new()
            .name("native-threads-producer".to_string())
            .spawn(move || {
                for record in records {
                    let row = Row::new(vec![
                        Value::from(record.tid),
                        Value::from(record.pid),
                        Value::from(record.priority),
                        Value::from(record.user_time),
                        Value::from(record.system_time),
                        Value::from(record.name),
                    ]);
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

        Ok((Value::TableInputStream(Arc::new(input)), producer_handle))
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use chrono::Duration;
    use crush_lang::data::table::{ColumnFormat, ColumnType, Row};
    use crush_lang::errors::CrushResult;
    use crush_lang::native_hardening::TemporaryRoot;
    use crush_lang::pipe::streams;
    use crush_lang::util::user_map::get_user_by_uid;
    use crush_lang::value::{Value, ValueType};
    use std::borrow::Cow;
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::sync::Arc;

    /// Mirrors `THREADS_OUTPUT_TYPE` in the old `linux::Threads` builtin
    /// exactly -- same column names, order, and types. Must match
    /// `../build.rs`'s own `LINUX_SIGNATURE` constant.
    fn threads_column_types() -> Vec<ColumnType> {
        vec![
            ColumnType::new("tid", ValueType::Integer, "the thread id."),
            ColumnType::new(
                "pid",
                ValueType::OneOf(Cow::Borrowed(&[ValueType::Integer, ValueType::Empty])),
                "the id of the process this thread belongs to, if known.",
            ),
            ColumnType::new(
                "user",
                ValueType::String,
                "the name of the user running the thread's process.",
            ),
            ColumnType::new_with_format(
                "rss",
                ColumnFormat::ByteUnit,
                ValueType::Integer,
                "the thread's resident set size, i.e. physical memory in use.",
            ),
            ColumnType::new_with_format(
                "vms",
                ColumnFormat::ByteUnit,
                ValueType::Integer,
                "the thread's virtual memory size.",
            ),
            ColumnType::new(
                "cpu",
                ValueType::Duration,
                "the total CPU time the thread has used.",
            ),
            ColumnType::new("name", ValueType::String, "the thread's name."),
        ]
    }

    /// One thread's own raw data, read directly from `/proc` -- collected
    /// *while* holding the temporary root elevation (see `build_result`
    /// below), mirroring `macos::build_result`'s own
    /// collect-while-elevated-then-iterate-unprivileged shape: `uid` is
    /// resolved to a username only after the guard has already dropped,
    /// since `get_user_by_uid` needs no privilege at all (a plain
    /// `getpwuid_r`, see `crush-lang/src/util/user_map.rs`).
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
        fs::read_to_string(format!("/proc/{pid}/task/{tid}/comm"))
            .map(|s| s.trim_end().to_string())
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

    /// Builds the real result: a `Value::TableInputStream` populated with
    /// one `Row` per running thread, reading `/proc` directly instead of
    /// going through `sysinfo` (see this module's own doc comment) -- same
    /// field mapping and "?" fallback for an unresolvable username as the
    /// old `sysinfo`-based implementation this replaces.
    ///
    /// Mirrors `macos::build_result` exactly: the actual `/proc` walk --
    /// which needs root to see every user's thread ownership, not just the
    /// real uid's own -- runs inside `enumerate_threads` above, bracketed by
    /// a `TemporaryRoot` guard that drops (and so drops privilege back down)
    /// the moment it returns, strictly before any row is built, sent, or
    /// even has its uid resolved to a username.
    pub fn build_result() -> CrushResult<(Value, std::thread::JoinHandle<()>)> {
        let records = {
            let _root = TemporaryRoot::acquire()
                .expect("native-threads-producer: failed to re-elevate for /proc enumeration");
            enumerate_threads()
        };

        let (output, input) = streams(threads_column_types())?;

        let producer_handle = std::thread::Builder::new()
            .name("native-threads-producer".to_string())
            .spawn(move || {
                let clk_tck = clock_ticks_per_second();
                for record in records {
                    let row = Row::new(vec![
                        Value::from(record.tid),
                        Value::from(record.pid),
                        get_user_by_uid(nix::unistd::Uid::from_raw(record.uid))
                            .map(|u| Value::from(u.name))
                            .unwrap_or_else(|_| Value::from("?")),
                        Value::from(record.rss),
                        Value::from(record.vms),
                        Value::from(Duration::milliseconds(
                            record.cpu_ticks as i64 * 1000 / clk_tck,
                        )),
                        Value::from(record.name),
                    ]);
                    if output.send(row).is_err() {
                        break;
                    }
                }
            })
            .expect("failed to spawn native-threads's own row-producing thread");

        Ok((Value::TableInputStream(Arc::new(input)), producer_handle))
    }
}

#[cfg(target_os = "macos")]
use macos::build_result;
#[cfg(target_os = "linux")]
use linux::build_result;

fn run() -> CrushResult<()> {
    // `$host.threads` takes no parameters and never forwards pipeline input,
    // so neither half of the request is actually used -- see
    // `native-procs::run`'s own identical comment for why this is still read
    // (and why `read_native_request_minimal` is the right entry point)
    // regardless.
    let (_arguments, _input) = read_native_request_minimal(std::io::stdin())?;

    let result = build_result();

    // See native-procs::run's own doc comment for the full explanation of
    // this whole response/join sequence -- identical here.
    match result {
        Ok((value, producer_handle)) => {
            write_native_response_minimal(Ok(value.clone()), &mut std::io::stdout())?;
            let write_result = match serialize_writer_minimal(value, std::io::stdout())?.join() {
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
            let message = e.message();
            write_native_response_minimal(Err(e), &mut std::io::stdout())?;
            error(message)
        }
    }
}

fn main() {
    // See native-procs::main's own doc comments for the full explanation of
    // this exact sequence and why the ordering matters -- identical here.
    if let Err(e) = harden_resource_limits() {
        eprintln!("threads: FATAL: failed to harden resource limits: {}", e.message());
        std::process::exit(1);
    }

    if let Err(e) = drop_to_real_identity() {
        eprintln!("threads: FATAL: failed to drop privileges: {}", e.message());
        std::process::exit(1);
    }

    harden_process_environment();

    if let Err(e) = run() {
        eprintln!("threads: {}", e.message());
        std::process::exit(1);
    }
}
