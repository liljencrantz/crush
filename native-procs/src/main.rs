//! The real, standalone native-command binary for `$host.procs`: a process-table
//! listing. This replaces the old builtin of the same name (formerly `Procs`/
//! `procs()`/`PROCS_OUTPUT_TYPE` in `crush`'s own `src/builtins/host.rs`) -- see
//! that file's git history for the implementation this was migrated from.
//!
//! Speaks crush's native-command wire protocol over its own stdin/stdout:
//! crush's own `NativeCommand::eval` execs this binary, writes a
//! `NativeCommandRequest` frame followed by the bound-arguments struct (and,
//! since `$host.procs` takes no pipeline input, nothing else) to its stdin, and
//! reads this process's own response back from its stdout. Unlike `crush`
//! itself (which always uses `crush-lang/src/serialization/mod.rs`'s own full,
//! `crush_lang::value::Value`-based implementation), this binary reads the
//! request and writes its response through `crush-native-lang` -- a separate,
//! minimal value representation (`NativeValue`) and matching wire-protocol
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
//! This binary deliberately depends on `crush-lang` only narrowly (just
//! `errors`/`native_hardening`/`util::user_map` -- never `value`/`data`/
//! `serialization`/`pipe`), plus `crush-native-lang` (the minimal value
//! representation and wire-protocol implementation above) and `sysinfo` --
//! not on `crush` itself, which still carries every heavy, optional
//! dependency (`tonic`, `ssh2`, `dbus`, `battery`, ...) this binary has no
//! use for. No platform-specific crate (`libproc`/`mach2`, used only by
//! `native-threads`) is needed here either.

use chrono::Duration;
use crush_lang::errors::{CrushResult, error};
use crush_lang::native_hardening::{
    TemporaryRoot, drop_to_real_identity, harden_process_environment, harden_resource_limits,
};
use crush_lang::util::user_map::create_user_map;
use crush_native_lang::value::{NativeColumnFormat, NativeColumnType, NativeTableInput, NativeValue, NativeValueType, native_table_stream};
use crush_native_lang::{NativeResult, read_native_request_minimal, serialize_writer_minimal, write_native_response_minimal};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

/// Mirrors `PROCS_OUTPUT_TYPE` in the old builtin exactly: same column names, order,
/// and types (including the `rss`/`vms` byte-unit format annotation -- dropped on
/// the wire today since `ColumnType`'s `format` field has no serialization slot yet,
/// see that field's own doc comment in `types/src/column_type.rs`, but kept here for
/// whatever local fidelity that's still worth, e.g. if this binary's own output is
/// ever consumed without a serialization round trip).
fn procs_column_types() -> Vec<NativeColumnType> {
    vec![
        NativeColumnType::new("pid", NativeValueType::Integer),
        NativeColumnType::new(
            "ppid",
            NativeValueType::OneOf(vec![NativeValueType::Integer, NativeValueType::Empty]),
        ),
        NativeColumnType::new("user", NativeValueType::String),
        NativeColumnType::new_with_format("rss", NativeColumnFormat::ByteUnit, NativeValueType::Integer),
        NativeColumnType::new_with_format("vms", NativeColumnFormat::ByteUnit, NativeValueType::Integer),
        NativeColumnType::new("cpu", NativeValueType::Duration),
        NativeColumnType::new("status", NativeValueType::String),
        NativeColumnType::new("name", NativeValueType::String),
    ]
}

/// Builds the real result: a `NativeTableInput` populated with one row per
/// running process, using the exact same `sysinfo`-based enumeration/filtering logic
/// as the old builtin's own `procs()` function (same field mapping, same
/// `proc.thread_kind().is_none()` filter to exclude threads, same "?" fallback for an
/// unresolvable username).
///
/// The actual row-by-row production runs on its own background thread, not inline
/// here, and this returns the `NativeTableInput` immediately once that thread
/// is spawned -- not after it finishes. `native_table_stream(...)` is a *bounded*
/// (128-slot) channel: a real host easily has more than 128 processes, so sending
/// every row inline, before this function ever returns the stream to `run()`'s own
/// `serialize_writer_minimal` call (the thing that actually drains it, row by row,
/// as they're written to stdout), would fill that channel and block forever on the
/// 129th `send` -- a real deadlock this binary hit directly during its own
/// end-to-end testing (confirmed: the process only ever appeared to hang, never
/// erred, invisible from its own CLI output). Producer and consumer have to run
/// concurrently, exactly like a builtin's own `context.initialize_output(...)` call
/// does automatically as part of crush's normal job-execution model (each pipeline
/// stage already runs on its own thread there) -- a point this standalone binary has
/// to recreate by hand, since it has no job-execution model of its own.
///
/// Also returns the producer thread's own `JoinHandle`, so `run()` can join it
/// (after the consumer side has finished draining the stream, so this never
/// blocks on anything still in progress) and detect a panic mid-enumeration --
/// if the producer thread panicked, its own `output` sender is simply dropped
/// when its stack unwinds, which the reading side can't tell apart from a
/// clean, complete end of stream on its own. Without joining this handle and
/// checking it, a panic here would make `$host.procs` silently report a
/// *truncated* process list as a full success, with nothing in its own exit
/// status or output to say so -- a real caller (a monitoring/audit script
/// built on this) could draw a wrong, silently-wrong conclusion from
/// genuinely incomplete data.
///
/// `System::new()`/`refresh_processes(ProcessesToUpdate::All, ...)` -- the
/// actual OS-level queries that need root to see every user's process
/// ownership, not just `main`'s own already-dropped real uid's -- run
/// inside the spawned thread below, bracketed by a `TemporaryRoot` guard
/// that re-elevates for exactly that call and drops back down (via
/// `Drop`) the moment it returns, before a single row is built or sent.
/// This is the one place in this whole binary that ever runs at euid 0
/// again after `main`'s own `drop_to_real_identity` call.
///
/// Narrowed to just process data, not `new_all()`/`refresh_all()`'s own
/// CPU/memory/disk/network/component totals, none of which this binary
/// ever reads -- the same reason `crush-native-lang` exists at all: code
/// this binary never uses but still links is attack surface and size it
/// doesn't need to carry.
fn build_result() -> CrushResult<(NativeTableInput, std::thread::JoinHandle<()>)> {
    let users = create_user_map()?;

    let (output, input) = native_table_stream(procs_column_types());

    let producer_handle = std::thread::Builder::new()
        .name("native-procs-producer".to_string())
        .spawn(move || {
            let sys = {
                // Scoped so `_root` -- and so the re-elevation it holds --
                // drops as soon as `refresh_processes` returns, strictly
                // before the iteration/row-building below, which needs no
                // privilege at all. A failed re-elevation panics rather
                // than silently proceeding unprivileged (which would make
                // `refresh_processes` quietly enumerate only the real
                // uid's own, visible-without-privilege subset of
                // processes, exactly the "looks like it worked but
                // didn't" failure mode this project treats as worse than
                // a loud one); this thread's own `JoinHandle`, already
                // joined and checked by `run()` for exactly this reason,
                // is what surfaces that panic as a real error instead of
                // a silently truncated result.
                let _root = TemporaryRoot::acquire().expect(
                    "native-procs-producer: failed to re-elevate for sys.refresh_processes()",
                );
                let mut sys = System::new();
                // The plain `refresh_processes` convenience wrapper doesn't
                // request user info at all (confirmed directly: its own
                // hardcoded `ProcessRefreshKind` has no `.with_user(...)`
                // call), which would otherwise silently turn every row's
                // own `user` column into "?" -- caught by this binary's
                // own end-to-end testing, not by any type system. Listed
                // explicitly here instead: exactly the fields this
                // binary's own rows actually read (cpu, memory, user, exe
                // -- not disk usage/cwd/root/environ/cmd, which `.with_X()`
                // would otherwise beckon but which `procs_column_types()`
                // above never reports).
                sys.refresh_processes_specifics(
                    ProcessesToUpdate::All,
                    true,
                    ProcessRefreshKind::nothing()
                        .with_cpu()
                        .with_memory()
                        .with_user(UpdateKind::OnlyIfNotSet)
                        .with_exe(UpdateKind::OnlyIfNotSet),
                );
                sys
            };

            for (pid, proc) in sys.processes() {
                if proc.thread_kind().is_none() {
                    let row = vec![
                        NativeValue::from(pid.as_u32()),
                        proc.parent()
                            .map(|i| NativeValue::from(i.as_u32()))
                            .unwrap_or(NativeValue::Empty),
                        proc.user_id()
                            .and_then(|i| users.get(i))
                            .map(|s| NativeValue::from(s.as_str()))
                            .unwrap_or_else(|| NativeValue::from("?")),
                        NativeValue::from(proc.memory()),
                        NativeValue::from(proc.virtual_memory()),
                        NativeValue::Duration(Duration::milliseconds(proc.accumulated_cpu_time() as i64)),
                        NativeValue::from(proc.status().to_string()),
                        NativeValue::from(
                            proc.exe()
                                .map(|s| s.to_str())
                                .unwrap_or(proc.name().to_str())
                                .unwrap_or("<Invalid>"),
                        ),
                    ];
                    // The receiving end (crush's own process, reading this via
                    // `serialize_writer_minimal`'s background `write_table_stream`
                    // thread) may have already stopped listening -- e.g. a
                    // downstream `head`/early pipeline stop. That's an entirely
                    // ordinary, expected way for this loop to end early, not a bug,
                    // so a `send` failure here just stops enumerating rather than
                    // propagating as an error (there is nowhere left to propagate
                    // one to from a detached thread anyway).
                    if output.send(row).is_err() {
                        break;
                    }
                }
            }
            // `output` (the sender half) is dropped here, when this closure returns,
            // letting the reading side's own loop observe a clean end of stream once
            // every row sent above has been drained.
        })
        .expect("failed to spawn native-procs's own row-producing thread");

    Ok((input, producer_handle))
}

fn run() -> CrushResult<()> {
    // `$host.procs` takes no parameters and never forwards pipeline input, so
    // neither half of the request is actually used -- this exists so a malformed or
    // unreadable request is still surfaced as a real protocol error rather than
    // silently ignored. `read_native_request_minimal` (from `crush-native-lang`,
    // see that crate's own top doc comment) is this process's own read path --
    // unlike `crush-lang`'s own `read_native_request_auto`, it has no "unrestricted"
    // mode to fall back to at all, and so no live-privilege check to decide between
    // the two: every value it reads, setuid or not, goes through the same small,
    // structural scalar allowlist (the same one `read_native_request_restricted`
    // already enforces, just with no generic-deserializer code path reachable to
    // even consider falling back to). `procs` takes no arguments and no input, so
    // this has no effect on its normal behavior either way.
    let (_arguments, _input) = read_native_request_minimal(std::io::stdin())?;

    let result = build_result();

    // `write_native_response_minimal` only ever writes the small response header;
    // on `Ok`, the real result value (here, a genuine table stream) has to be
    // written separately, afterward, via `serialize_writer_minimal`, which needs
    // an owned destination so it can hand the stream off to its own background
    // thread -- see that function's own doc comment in `crush-native-lang/src/lib.rs`.
    match result {
        Ok((input, producer_handle)) => {
            write_native_response_minimal(Ok(()), &mut std::io::stdout())?;
            let write_result = match serialize_writer_minimal(NativeResult::Table(input), std::io::stdout())?.join() {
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
                // `CrushError::is_broken_pipe`'s own doc comment and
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
            // `CrushError` has no `Clone` impl, so the message is captured before `e`
            // is consumed by `write_native_response_minimal` -- used to build a fresh
            // error for this function's own return value, which is only ever reported
            // to stderr by `main` below (the real, structured error already made it to
            // crush's own process via the response frame just written).
            let message = e.message();
            write_native_response_minimal(Err(e), &mut std::io::stdout())?;
            error(message)
        }
    }
}

fn main() {
    // The literal first thing this process does, before even
    // `drop_to_real_identity` below: clamps resource limits, RLIMIT_CORE
    // to exactly zero among them -- see `harden_resource_limits`'s own doc
    // comment in `crush-lang`. This has to run before anything else, not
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
        eprintln!("procs: FATAL: failed to harden resource limits: {}", e.message());
        std::process::exit(1);
    }

    // Next: this is the single biggest privilege-reduction available to
    // this process -- only the row-producing thread's own, narrow
    // `sys.refresh_processes()` call (see `build_result` below) genuinely
    // needs root, to see every user's process ownership rather than just
    // the real uid's own, so there's no reason to carry that privilege through
    // the rest of this process's life, including the single most
    // attacker-facing thing it does: parsing an untrusted request off
    // stdin. A failure here is fatal, not logged-and-ignored like
    // `harden_resource_limits`'s own best-effort failures above -- see
    // `drop_to_real_identity`'s own doc comment for why continuing to run
    // at full privilege after a failed drop would be worse than refusing
    // to run at all.
    if let Err(e) = drop_to_real_identity() {
        eprintln!("procs: FATAL: failed to drop privileges: {}", e.message());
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
    harden_process_environment();

    if let Err(e) = run() {
        eprintln!("procs: {}", e.message());
        std::process::exit(1);
    }
}
