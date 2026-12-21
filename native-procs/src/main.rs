//! The real, standalone native-command binary for `$host.procs`: a process-table
//! listing. This replaces the old builtin of the same name (formerly `Procs`/
//! `procs()`/`PROCS_OUTPUT_TYPE` in `crush`'s own `src/builtins/host.rs`) -- see
//! that file's git history for the implementation this was migrated from.
//!
//! Speaks crush's native-command wire protocol over its own stdin/stdout:
//! crush's own `NativeCommand::eval` execs this binary, writes a
//! `RestrictedCommandRequest` frame followed by the bound-arguments struct (and,
//! since `$host.procs` takes no pipeline input, nothing else) to its stdin, and
//! reads this process's own response back from its stdout. Unlike `crush`
//! itself (which always uses `crush-lang/src/serialization/mod.rs`'s own full,
//! `crush_lang::value::Value`-based implementation), this binary reads the
//! request and writes its response through `crush-restricted-lang` -- a separate,
//! minimal value representation (`RestrictedValue`) and matching wire-protocol
//! implementation that has no code path for anything beyond a small scalar
//! allowlist plus a streamed table response, and never names
//! `crush_lang::value::Value` anywhere in this binary's own code at all. See
//! that crate's own top doc comment for the full rationale.
//!
//! `$host.procs` takes no parameters and expects no pipeline input, so the
//! request itself is read only to stay a well-behaved party to the protocol
//! (and to surface a malformed/unreadable request as a real error rather than
//! silently ignoring it) -- nothing in the bound-arguments struct or the
//! optional input value is actually used.
//!
//! This binary has no dependency on `crush-lang` at all, not even narrowly:
//! `errors`/`hardening`/`user_map` all come from `crush-restricted-lang` itself
//! (see that crate's own `hardening.rs`/`user_map.rs` doc comments for why
//! they live there instead of being reused from crush-lang directly -- a real
//! dependency on crush-lang, for anything, still compiles its entire source
//! as part of this binary's own build). Nor on `sysinfo` any more: process
//! enumeration now reads the OS directly, following the exact same
//! platform split `native-threads` already established -- `libproc` on
//! macOS, raw `/proc` parsing plus `nix` on Linux -- for the same reason
//! `native-threads` dropped it (see that binary's own module doc comments):
//! `sysinfo`'s own cross-platform abstraction carries real code (CPU/disk/
//! network/component scanning paths) this binary never reaches, on top of
//! being one more real dependency to audit for a setuid-eligible binary.
//! Not on `crush` itself either, which still carries every heavy, optional
//! dependency (`tonic`, `ssh2`, `dbus`, `battery`, ...) this binary has no
//! use for.

use crush_restricted_lang::errors::{RestrictedError, RestrictedResult, error};
use crush_restricted_lang::hardening::{
    drop_to_real_identity_permanently, drop_to_real_identity_temporarily, harden_process_environment, harden_resource_limits,
};
use crush_restricted_lang::value::{RestrictedColumnFormat, RestrictedColumnType, RestrictedValueType};
use crush_restricted_lang::{RestrictedOutcome, negotiate_restricted_protocol_version, read_restricted_request_minimal, serialize_writer_minimal, write_restricted_response_minimal};

/// Mirrors `PROCS_OUTPUT_TYPE` in the old builtin exactly: same column names,
/// order, and types -- shared by both platforms' own `build_result`, exactly
/// like the old `sysinfo`-based implementation reported one schema
/// regardless of platform (unlike `native-threads`, whose two platforms
/// genuinely expose different raw fields -- see that binary's own module doc
/// comment).
fn procs_column_types() -> Vec<RestrictedColumnType> {
    vec![
        RestrictedColumnType::new("pid", RestrictedValueType::Integer),
        RestrictedColumnType::new(
            "ppid",
            RestrictedValueType::OneOf(vec![RestrictedValueType::Integer, RestrictedValueType::Empty]),
        ),
        RestrictedColumnType::new("user", RestrictedValueType::String),
        RestrictedColumnType::new_with_format("rss", RestrictedColumnFormat::ByteUnit, RestrictedValueType::Integer),
        RestrictedColumnType::new_with_format("vms", RestrictedColumnFormat::ByteUnit, RestrictedValueType::Integer),
        RestrictedColumnType::new("cpu", RestrictedValueType::Duration),
        RestrictedColumnType::new("status", RestrictedValueType::String),
        RestrictedColumnType::new("name", RestrictedValueType::String),
    ]
}

#[cfg(target_os = "macos")]
mod macos {
    use super::procs_column_types;
    use chrono::Duration;
    use crush_restricted_lang::errors::RestrictedResult;
    use crush_restricted_lang::hardening::{TemporaryRoot, drop_to_real_identity_permanently};
    use crush_restricted_lang::user_map::username_for_uid;
    use crush_restricted_lang::value::{RestrictedTableInput, RestrictedValue, restricted_table_stream};
    use libproc::proc_pid::{pidinfo, pidpath};
    use libproc::processes::{ProcFilter, pids_by_type};
    use libproc::task_info::TaskAllInfo;
    use mach2::mach_time::mach_timebase_info;

    /// One process's own raw data, collected *while* holding the temporary
    /// root elevation (see `build_result` below) -- same
    /// collect-while-elevated-then-iterate-unprivileged shape
    /// `native-threads::macos::build_result` already uses, for the same
    /// reason: nothing from `libproc` itself has to be `Send` across the
    /// point where privilege gets dropped back down, and `uid` is resolved
    /// to a username only afterward, since that needs no privilege at all.
    struct ProcRecord {
        pid: u32,
        ppid: Option<u32>,
        uid: u32,
        rss: u64,
        vms: u64,
        cpu_ticks: i64,
        status: &'static str,
        name: String,
    }

    /// `proc_bsdinfo.pbi_status`'s own raw values, straight from
    /// `<sys/proc.h>`'s `SIDL`/`SRUN`/`SSLEEP`/`SSTOP`/`SZOMB` (1 through 5) --
    /// mapped to the exact same label strings the old `sysinfo`-based
    /// implementation's own `ProcessStatus::Display` produced on macOS
    /// (confirmed directly against `sysinfo`'s own source), so this binary's
    /// own output is unchanged for any caller or script matching against a
    /// `status` string.
    fn status_label(status: u32) -> &'static str {
        match status {
            1 => "Idle",
            2 => "Runnable",
            3 => "Sleeping",
            4 => "Stopped",
            5 => "Zombie",
            _ => "Unknown",
        }
    }

    /// Builds the real result: a `RestrictedTableInput` populated with one row
    /// per running process, using `libproc`'s combined `TaskAllInfo`
    /// (`BSDInfo` for pid/ppid/uid/status/name, `TaskInfo` for memory/CPU --
    /// the same two structs the old `sysinfo`-based implementation's own
    /// macOS backend reads under the hood) instead of `sysinfo`.
    ///
    /// All of the actual enumeration -- the part that needs root to see
    /// every user's processes, not just the real uid's own -- happens up
    /// front, into a plain, owned `Vec<ProcRecord>`, while a `TemporaryRoot`
    /// guard is held; that guard drops as soon as this function's own
    /// collection loop finishes, strictly before any row is built or sent on
    /// the background thread below. Mirrors
    /// `native-threads::macos::build_result`'s own shape exactly, including
    /// why a failed re-elevation panics rather than silently proceeding
    /// unprivileged -- see that function's own doc comment.
    pub fn build_result() -> RestrictedResult<(RestrictedTableInput, std::thread::JoinHandle<()>)> {
        let records = {
            let _root = TemporaryRoot::acquire()
                .expect("native-procs-producer: failed to re-elevate for libproc enumeration");

            // `pti_total_user`/`pti_total_system` are raw mach absolute-time
            // tick counts, the same unit `native-threads::macos`'s own
            // `pth_user_time`/`pth_system_time` are in -- converted to real
            // nanoseconds via the same `mach_timebase_info`-based integer
            // arithmetic, not `sysinfo`'s own floating-point millisecond
            // rounding, for the same precision reason that binary already
            // established.
            let mut info: mach_timebase_info = mach_timebase_info { numer: 0, denom: 0 };
            unsafe {
                mach_timebase_info(std::ptr::addr_of_mut!(info));
            }

            let mut records = Vec::new();
            if let Ok(pids) = pids_by_type(ProcFilter::All) {
                for pid in pids {
                    let Ok(task) = pidinfo::<TaskAllInfo>(pid as i32, 0) else {
                        continue;
                    };
                    // Prefers the real executable path (`proc_pidpath`, the
                    // same primitive `sysinfo`'s own `proc.exe()` uses on
                    // macOS), falling back to `pbi_name` only when that
                    // fails -- matching the old, `sysinfo`-based
                    // implementation's own `proc.exe().unwrap_or(proc.name())`
                    // preference exactly. `pbi_name`'s own fixed 32-byte
                    // buffer is read only up to its first NUL: the kernel
                    // does not reliably zero bytes *after* the name on every
                    // macOS version, so filtering for "nonzero bytes
                    // anywhere in the buffer" (rather than stopping at the
                    // first NUL) can append stale, reused kernel memory onto
                    // the end of a real name -- caught directly by this
                    // binary's own end-to-end testing (a `name` column
                    // showing a short, legitimate-looking name with extra
                    // garbage characters appended).
                    let name = pidpath(pid as i32).unwrap_or_else(|_| {
                        // Bytes that aren't valid UTF-8 keep their raw bytes
                        // (see the `pua-escape` crate).
                        let bytes: Vec<u8> = task
                            .pbsd
                            .pbi_name
                            .iter()
                            .map(|c| i8::cast_unsigned(*c))
                            .take_while(|c| *c != 0)
                            .collect();
                        pua_escape::decode_vec(bytes)
                    });
                    records.push(ProcRecord {
                        pid: task.pbsd.pbi_pid,
                        // `pbi_ppid` is 0 for a process with no parent (e.g.
                        // pid 0 itself) -- same "no parent" meaning
                        // `proc.parent()` gave the old, `sysinfo`-based
                        // implementation as a plain `None`.
                        ppid: if task.pbsd.pbi_ppid == 0 { None } else { Some(task.pbsd.pbi_ppid) },
                        uid: task.pbsd.pbi_uid,
                        rss: task.ptinfo.pti_resident_size,
                        vms: task.ptinfo.pti_virtual_size,
                        cpu_ticks: (task.ptinfo.pti_total_user + task.ptinfo.pti_total_system) as i64
                            * i64::from(info.numer)
                            / i64::from(info.denom),
                        status: status_label(task.pbsd.pbi_status),
                        name,
                    });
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

        let (output, input) = restricted_table_stream(procs_column_types());

        let producer_handle = std::thread::Builder::new()
            .name("native-procs-producer".to_string())
            .spawn(move || {
                for record in records {
                    let row = vec![
                        RestrictedValue::from(record.pid),
                        record.ppid.map(RestrictedValue::from).unwrap_or(RestrictedValue::Empty),
                        username_for_uid(record.uid)
                            .map(RestrictedValue::from)
                            .unwrap_or_else(|| RestrictedValue::from("?")),
                        RestrictedValue::from(record.rss),
                        RestrictedValue::from(record.vms),
                        RestrictedValue::Duration(Duration::nanoseconds(record.cpu_ticks)),
                        RestrictedValue::from(record.status),
                        RestrictedValue::from(record.name),
                    ];
                    // See native-threads::macos::build_result's own identical
                    // comment: the reading side having already stopped
                    // listening is entirely ordinary, not a bug.
                    if output.send(row).is_err() {
                        break;
                    }
                }
            })
            .expect("failed to spawn native-procs's own row-producing thread");

        Ok((input, producer_handle))
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::procs_column_types;
    use chrono::Duration;
    use crush_restricted_lang::errors::RestrictedResult;
    use crush_restricted_lang::hardening::{TemporaryRoot, drop_to_real_identity_permanently};
    use crush_restricted_lang::user_map::username_for_uid;
    use crush_restricted_lang::value::{RestrictedTableInput, RestrictedValue, restricted_table_stream};
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    /// One process's own raw data, read directly from `/proc` -- collected
    /// *while* holding the temporary root elevation (see `build_result`
    /// below), mirroring `native-threads::linux::build_result`'s own
    /// collect-while-elevated-then-iterate-unprivileged shape.
    struct ProcRecord {
        pid: u32,
        ppid: Option<u32>,
        uid: u32,
        rss: u64,
        vms: u64,
        cpu_ticks: u64,
        status: &'static str,
        name: String,
    }

    /// See `native-threads::linux`'s own identical function for why this is
    /// read live rather than hardcoded.
    fn clock_ticks_per_second() -> i64 {
        nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
            .ok()
            .flatten()
            .unwrap_or(100)
    }

    /// `/proc/[pid]/statm`'s first two (of seven) whitespace-separated
    /// fields -- `size` (virtual memory) and `resident` (physical memory),
    /// both in pages, converted to bytes via `_SC_PAGE_SIZE`. Same function
    /// `native-threads::linux` uses for its own, process-wide memory fields.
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

    /// `/proc/[pid]/stat`'s own single-character state field (field 3) --
    /// mapped to the exact same label strings `sysinfo`'s own Linux
    /// `ProcessStatus::Display` produced (confirmed directly against
    /// `sysinfo`'s own source, including its own `From<char>` mapping), so
    /// this binary's own output is unchanged for any caller or script
    /// matching against a `status` string.
    fn status_label(state: char) -> &'static str {
        match state {
            'R' => "Runnable",
            'S' => "Sleeping",
            'I' => "Idle",
            'D' => "UninterruptibleDiskSleep",
            'Z' => "Zombie",
            'T' => "Stopped",
            't' => "Tracing",
            'X' | 'x' => "Dead",
            'K' => "Wakekill",
            'W' => "Waking",
            'P' => "Parked",
            _ => "Unknown",
        }
    }

    /// `/proc/[pid]/stat`'s own `state`(3)/`ppid`(4)/`utime`(14)/`stime`(15)
    /// fields. Field 2 (`comm`) is parenthesized and may itself contain
    /// spaces or parentheses, so this skips past it by finding the *last*
    /// `)` rather than splitting naively on whitespace from the start -- the
    /// same hazard `native-threads::linux::read_thread_cpu_ticks` already
    /// guards against for its own, per-thread equivalent.
    fn read_proc_stat(pid: u32) -> Option<(char, Option<u32>, u64)> {
        let contents = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after_comm = contents.rsplit_once(')')?.1;
        let fields: Vec<&str> = after_comm.split_whitespace().collect();
        // `fields[0]` is field 3 (`state`), so field 4 (`ppid`) is
        // `fields[1]`, field 14 (`utime`) is `fields[11]`, and field 15
        // (`stime`) is `fields[12]`.
        let state = fields.first()?.chars().next()?;
        let ppid: u32 = fields.get(1)?.parse().ok()?;
        let utime: u64 = fields.get(11)?.parse().ok()?;
        let stime: u64 = fields.get(12)?.parse().ok()?;
        Some((state, if ppid == 0 { None } else { Some(ppid) }, utime + stime))
    }

    /// `/proc/[pid]/exe` is a symlink to the process's own executable path --
    /// preferred when readable, matching the old, `sysinfo`-based
    /// implementation's own `proc.exe().unwrap_or(proc.name())`
    /// preference; falls back to `/proc/[pid]/comm` (just the short process
    /// name, with no escaping hazard, unlike `stat`'s own parenthesized
    /// `comm` field above) for a process whose `/exe` isn't readable (e.g. a
    /// zombie).
    fn read_proc_name(pid: u32) -> String {
        fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            // A name that isn't valid UTF-8 keeps its raw bytes (see the
            // `pua-escape` crate) rather than being dropped or replaced.
            .map(pua_escape::from_path_buf)
            .unwrap_or_else(|| {
                fs::read(format!("/proc/{pid}/comm"))
                    .map(|b| pua_escape::decode_vec(b).trim_end().to_string())
                    .unwrap_or_else(|_| "<Invalid>".to_string())
            })
    }

    /// Walks `/proc/[pid]/` for every process on the system -- the real,
    /// std-library-plus-`nix`-only replacement for the old `sysinfo`-based
    /// enumeration (see this binary's own top-of-file doc comment on why
    /// `sysinfo` was dropped entirely). A process that exits between being
    /// listed and being read is skipped via `?`/`continue`, not reported as
    /// an error -- an ordinary race against a live, running system.
    fn enumerate_processes() -> Vec<ProcRecord> {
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
            let Some((state, ppid, cpu_ticks)) = read_proc_stat(pid) else {
                continue; // process exited between being listed and having its /stat read
            };
            records.push(ProcRecord {
                pid,
                ppid,
                uid,
                rss,
                vms,
                cpu_ticks,
                status: status_label(state),
                name: read_proc_name(pid),
            });
        }
        records
    }

    /// Builds the real result: a `RestrictedTableInput` populated with one row
    /// per running process, reading `/proc` directly instead of going
    /// through `sysinfo`. Mirrors `native-threads::linux::build_result`
    /// exactly: the actual `/proc` walk -- which needs root to see every
    /// user's process ownership, not just the real uid's own -- runs inside
    /// `enumerate_processes` above, bracketed by a `TemporaryRoot` guard
    /// that drops (and so drops privilege back down) the moment it returns,
    /// strictly before any row is built, sent, or even has its uid resolved
    /// to a username.
    pub fn build_result() -> RestrictedResult<(RestrictedTableInput, std::thread::JoinHandle<()>)> {
        let records = {
            let _root = TemporaryRoot::acquire()
                .expect("native-procs-producer: failed to re-elevate for /proc enumeration");
            enumerate_processes()
        };
        // `_root` (the one `TemporaryRoot` this process ever acquires) has
        // been dropped by now. Close off root for good -- saved uid included
        // -- before any row is built, sent, or has a field (e.g. a username)
        // resolved from the collected data. Fatal on failure: see
        // `drop_to_real_identity_permanently`'s own doc comment.
        drop_to_real_identity_permanently()?;

        let (output, input) = restricted_table_stream(procs_column_types());

        let producer_handle = std::thread::Builder::new()
            .name("native-procs-producer".to_string())
            .spawn(move || {
                let clk_tck = clock_ticks_per_second();
                for record in records {
                    let row = vec![
                        RestrictedValue::from(record.pid),
                        record.ppid.map(RestrictedValue::from).unwrap_or(RestrictedValue::Empty),
                        username_for_uid(record.uid)
                            .map(RestrictedValue::from)
                            .unwrap_or_else(|| RestrictedValue::from("?")),
                        RestrictedValue::from(record.rss),
                        RestrictedValue::from(record.vms),
                        RestrictedValue::Duration(Duration::milliseconds(
                            record.cpu_ticks as i64 * 1000 / clk_tck,
                        )),
                        RestrictedValue::from(record.status),
                        RestrictedValue::from(record.name),
                    ];
                    if output.send(row).is_err() {
                        break;
                    }
                }
            })
            .expect("failed to spawn native-procs's own row-producing thread");

        Ok((input, producer_handle))
    }
}

#[cfg(target_os = "macos")]
use macos::build_result;
#[cfg(target_os = "linux")]
use linux::build_result;

/// `run()`'s own real body -- pulled out as a function generic over `reader`/
/// `destination` purely so it's unit-testable without touching this
/// process's own real stdin/stdout; `run()` below is the only real caller,
/// and always passes the genuine ones. See that function's own doc comment
/// for why this split exists.
fn run_with_request<R: std::io::Read>(mut reader: R, destination: &mut dyn std::io::Write) -> RestrictedResult<()> {
    // Runs this crate's own responder side of the live pup version handshake
    // before reading the real request -- the counterpart to `crush-lang`'s
    // `negotiate_as_initiator`, called by `native.rs`'s own `eval()` (Task 7)
    // right after spawning this process, before it writes the real request.
    // On the parent side that call runs on its own dedicated thread, raced
    // against the job's `control_receiver` via the same `wait_with_control`
    // helper the later response/exit waits use -- not a plain synchronous
    // call on `eval`'s own thread -- specifically so a `Terminate` arriving
    // while this process is still mid-handshake (e.g. never speaking it at
    // all) can still reach and kill it; see `eval`'s own comments for why a
    // synchronous call there would reintroduce exactly the deadlock
    // `tests/native_command_terminate_kills_child.crush` exists to catch.
    // None of that concurrency lives here, though: from this process's own
    // side, it's still a single ordinary blocking call, which must happen
    // first -- `read_restricted_request_minimal` below would otherwise try
    // to parse the handshake's own frames as the request itself.
    negotiate_restricted_protocol_version(&mut reader, destination)?;

    // `$host.procs` takes no parameters and never forwards pipeline input, so
    // neither half of the request is actually used -- this exists so a malformed or
    // unreadable request is still surfaced as a real protocol error rather than
    // silently ignored. `read_restricted_request_minimal` (from `crush-restricted-lang`,
    // see that crate's own top doc comment) is this process's own read path --
    // unlike `crush-lang`'s own `read_native_request_auto`, it has no "unrestricted"
    // mode to fall back to at all, and so no live-privilege check to decide between
    // the two: every value it reads, setuid or not, goes through the same small,
    // structural scalar allowlist (the same one `read_native_request_restricted`
    // already enforces, just with no generic-deserializer code path reachable to
    // even consider falling back to). `procs` takes no arguments and no input, so
    // this has no effect on its normal behavior either way.
    //
    // Folded into the same `Result` `build_result()` itself produces (rather
    // than an earlier, separate `?`) so a malformed/unreadable request goes
    // through the exact same structured-error-response path below as any
    // other failure, instead of bailing out before any response frame is
    // ever written -- see the `Err(e)` arm's own doc comment.
    let result = read_restricted_request_minimal(reader).and_then(|(_arguments, _input)| build_result());

    // `write_restricted_response_minimal` only ever writes the small response header;
    // on `Ok`, the real result value (here, a genuine table stream) has to be
    // written separately, afterward, via `serialize_writer_minimal`, which needs
    // an owned destination so it can hand the stream off to its own background
    // thread -- see that function's own doc comment in `crush-restricted-lang/src/lib.rs`.
    // (That later, table-streaming write always targets this process's own real
    // stdout, unlike the small header write just below, which goes to whichever
    // `destination` the caller passed in -- the Ok path is never exercised by this
    // function's own tests, only `run()`'s real, non-test caller.)
    match result {
        Ok((input, producer_handle)) => {
            write_restricted_response_minimal(&[], Ok(()), destination)?;
            let write_result = match serialize_writer_minimal(RestrictedOutcome::Table(input), std::io::stdout())?.join() {
                Ok(()) => Ok(()),
                // The downstream consumer (crush's own process, reading this
                // response back over the same pipe) stopped reading early --
                // the canonical, entirely normal case of `$host.procs | head 1`
                // or any other early-exit pipeline stage. The response this
                // process already had to send is unaffected and was correct as
                // far as it got; failing *this* process's own exit status over
                // the recipient simply not wanting the rest of the stream would
                // just be user-facing noise (a "Broken pipe" message on every
                // such pipeline) for a condition that isn't a failure of
                // `procs` itself at all. This mirrors the exact same treatment
                // crush's own calling side already gives the equivalent
                // situation on the other end of this same pipe -- see
                // `RestrictedError::is_broken_pipe`'s own doc comment and
                // `crush-lang/src/command/native.rs`'s `is_benign_broken_pipe`.
                // Any *other* I/O error kind (disk full, permission denied,
                // etc.) still propagates below as a real failure.
                Err(err) if err.is_broken_pipe() => Ok(()),
                Err(err) => Err(err),
            };
            // Joined only now, after the writer side has already finished
            // draining the stream -- by this point the producer has either
            // completed normally (its own `output` sender already dropped,
            // which is exactly what let the writer's read loop see a clean
            // end of stream) or it panicked and already unwound, so this can
            // never block on anything still in progress. See `build_result`'s
            // own doc comment for why this join -- not just the stream itself
            // appearing to complete -- is what actually detects a truncated
            // result rather than silently reporting one as a full success.
            match (producer_handle.join(), write_result) {
                (Ok(()), write_result) => write_result,
                // The writer side already failed in its own, more specific
                // way (e.g. a real I/O error, not a benign broken pipe) --
                // keep that as the primary failure rather than masking it
                // with the producer panic that was likely its own cause.
                (Err(_), Err(e)) => Err(e),
                (Err(_), Ok(())) => error(
                    "native-procs's own row-producing thread panicked mid-enumeration -- \
                     the process list above may be incomplete",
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
            // `message()` only borrows `e` (no `Clone` impl on `RestrictedError`
            // itself), so it's read here -- for this function's own return value,
            // only ever reported to stderr by `main` below -- *before* `e` itself
            // is moved into `write_restricted_response_minimal`, preserving its
            // real variant (`InvalidData`/`IoError`) on the wire rather than
            // re-wrapping the message into a fresh, always-`InvalidData` error
            // (which is what `String::into()` would produce).
            let message = e.message();
            write_restricted_response_minimal(&[], Err(e), destination)?;
            error(message)
        }
    }
}

fn run() -> RestrictedResult<()> {
    run_with_request(std::io::stdin(), &mut std::io::stdout())
}

/// Builds a structured `RestrictedCommandResponse{error: ...}` for a
/// hardening/identity-drop failure in `main()` below and writes it to
/// `destination` -- extracted out of `main()`'s own body (which never
/// returns a `Result` and calls `std::process::exit` directly) so this
/// logic is unit-testable without actually exiting the process.
///
/// `context` is prefixed onto `error`'s own message (e.g. `"resource
/// limits: <os error message>"`), the same context `main()`'s matching
/// `eprintln!` already names, so a caller reading the wire response alone
/// -- not just a human watching stderr -- can still tell which
/// hardening/identity-drop step actually failed. The error's own `code()`
/// (and, for an `IoError`, its `broken_pipe` flag) is preserved unchanged;
/// only the message gains the prefix.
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
    // The literal first thing this process does, before even
    // `drop_to_real_identity_temporarily` below: clamps resource limits, RLIMIT_CORE
    // to exactly zero among them -- see `harden_resource_limits`'s own doc
    // comment in `crush-restricted-lang`. This has to run before anything else, not
    // merely early: a crash during privilege-dropping itself, while this
    // process may still be sitting at full, inherited euid-0 privilege,
    // must never be able to write a core dump capturing whatever
    // sensitive, still-privileged state existed at that exact moment.
    //
    // Fatal here, unlike `harden_resource_limits`'s own generic "best
    // effort, log and continue" framing (still the right default for a
    // native command with nothing privilege-sensitive at stake) -- this
    // one specifically guards the privilege-dropping sequence immediately
    // below, so a failure to lower it must stop this process before it
    // ever carries root privilege any further, not just log a warning and
    // carry on regardless.
    if let Err(e) = harden_resource_limits() {
        let message = e.message();
        let _ = report_hardening_failure("resource limits", e, &mut std::io::stdout());
        eprintln!("procs: FATAL: failed to harden resource limits: {}", message);
        std::process::exit(1);
    }

    // Next: reduce euid/egid to the real ids. This is only the *temporary*
    // drop -- the saved uid stays 0 so `build_result`'s one `TemporaryRoot`
    // can re-elevate for the listing, after which `build_result` calls
    // `drop_to_real_identity_permanently`. This is the single biggest privilege-reduction available to
    // this process -- only the row-producing thread's own, narrow
    // enumeration call (see `build_result` below) genuinely needs root, to
    // see every user's process ownership rather than just the real uid's
    // own, so there's no reason to carry that privilege through
    // the rest of this process's life, including the single most
    // attacker-facing thing it does: parsing an untrusted request off
    // stdin. A failure here is fatal, not logged-and-ignored like
    // `harden_resource_limits`'s own best-effort failures above -- see
    // `drop_to_real_identity_temporarily`'s own doc comment for why continuing to run
    // at full privilege after a failed drop would be worse than refusing
    // to run at all.
    if let Err(e) = drop_to_real_identity_temporarily() {
        let message = e.message();
        let _ = report_hardening_failure("privilege drop", e, &mut std::io::stdout());
        eprintln!("procs: FATAL: failed to drop privileges: {}", message);
        std::process::exit(1);
    }

    // Next: see `harden_process_environment`'s own doc comment for why
    // this has to run this early too, not merely "early" -- a dynamic
    // library loaded via `dlopen` by anything that runs before this --
    // this binary's own code, or a std/dependency internal triggered by
    // ordinary use -- is subject to the inherited, attacker-supplied
    // environment's own library search path variables, unlike the
    // already-sanitized initial exec-time dynamic linking into this
    // process. This still matters even after dropping privilege above:
    // the row-producing thread briefly re-elevates back to root later (via
    // `TemporaryRoot`), and a library loaded *before* that point, while
    // unprivileged, would still be live in this same process once it does.
    if let Err(e) = harden_process_environment(&[]) {
        let message = e.message();
        let _ = report_hardening_failure("process environment", e, &mut std::io::stdout());
        eprintln!("procs: FATAL: failed to harden the process environment: {}", message);
        std::process::exit(1);
    }

    if let Err(e) = run() {
        eprintln!("procs: {}", e.message());
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crush_restricted_lang::model;
    use prost::Message;
    use std::io::Read as _;

    /// The bytes a real initiator (`negotiate_as_initiator`, crush-lang's
    /// own Task 3) sends as the very first thing on the wire -- a
    /// `ProtocolSupported` frame naming a range covering
    /// `RESTRICTED_PUP_VERSION`. `run_with_request` now always negotiates
    /// (`negotiate_restricted_protocol_version`) before reading anything
    /// else, so every hand-built `reader` below has to start with this.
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

    /// `handshake_bytes()` followed by `rest` -- the shape every hand-built
    /// request below now needs.
    fn with_handshake(rest: Vec<u8>) -> Vec<u8> {
        let mut bytes = handshake_bytes();
        bytes.extend(rest);
        bytes
    }

    /// Skips over one length-delimited frame (the `ProtocolNegotiationResult`
    /// handshake reply `negotiate_restricted_protocol_version` always writes
    /// first) and returns the remaining bytes -- a plain varint-length skip,
    /// not a real decode, since every caller here only cares about what
    /// comes after.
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

    /// A `Read` that always fails with a real `std::io::Error` (not an
    /// ordinary end-of-stream) on every read -- drives
    /// `read_restricted_request_minimal` into returning a genuine
    /// `RestrictedError::IoError`, the same shape a real I/O failure on the
    /// actual stdin pipe would produce, without needing any real pipe.
    struct FailingReader;

    impl std::io::Read for FailingReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "boom"))
        }
    }

    /// Finding 1 regression test: a pre-output failure that's genuinely an
    /// `IoError` must be reported on the wire with its real variant
    /// (`"IOError"`), not silently downgraded to `"InvalidData"` by being
    /// re-wrapped through `String -> RestrictedError`'s `From` impl, which
    /// always produces `InvalidData` regardless of the original error's own
    /// kind (see `errors.rs`'s own `From<String>`).
    #[test]
    fn io_error_reading_the_request_reports_as_io_error_on_the_wire() {
        let mut buf = Vec::new();
        // A real handshake first (so negotiation itself succeeds), then the
        // failure this test is actually about, once `run_with_request` moves
        // on to reading the real request.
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

    /// Finding 2 regression test: a malformed/unreadable request -- by far
    /// the most common real-world pre-output failure -- must still produce
    /// a real, structured `Error` response frame on the wire. Before
    /// request-reading was folded into the same `Result` `build_result()`
    /// produces, this case bailed out of `run` via an earlier, separate `?`
    /// *before* the match that writes a response at all, so `buf` would
    /// have stayed empty here.
    #[test]
    fn malformed_request_still_produces_a_structured_error_response() {
        let mut buf = Vec::new();
        // A real handshake, successfully negotiated, followed by nothing at
        // all -- the empty-request case this test is actually about is what
        // comes *after* negotiation, not the handshake itself.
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
