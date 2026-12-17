/// Functions that execute the contents of a string or file as Crush code.
use crate::lang::ast::lexer::LanguageMode;
use crate::lang::ast::source::SourceType::Input;
use crate::lang::ast::source::{Source, SourceType};
use crate::lang::command_invocation::CommandInvocation;
use crate::lang::errors::{CrushResult, command_error, data_error, error};
use crate::lang::job::Job;
use crate::lang::pipe::{ValueSender, empty_channel, immediate_pipeline_value, pipe};
use crate::lang::data::table::{ColumnType, Row};
use crate::lang::serialization::{
    CreditSink, PUP_SUPPORTED_LIVE_VERSIONS, ResponseContext, deserialize_reader_sync,
    deserialize_reader, deserialize_reader_with_control, model, negotiate_as_responder,
    read_file_preamble, read_format_header, read_native_request, read_native_request_restricted,
    wrap_compressed_reader, write_native_request, serialize_native_response_value, spawn_detagging_pump,
    write_length_delimited, write_long_lived, write_native_response, write_response_error,
    write_response_log, write_table_row_frame, write_table_stream_header, write_tagged,
};
use crate::lang::state::contexts::JobContext;
use crate::lang::state::global_state::GlobalState;
use crate::lang::state::handles::JobType;
use crate::lang::state::handles::JobType::Background;
use crate::lang::state::scope::Scope;
use crate::lang::value::{Value, ValueDefinition, ValueType};
use crossbeam::channel::unbounded;
use prost::Message;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::{fs, thread};

pub fn file(
    global_env: &Scope,
    filename: &Path,
    output: &ValueSender,
    global_state: &GlobalState,
    is_module_root: bool,
) -> CrushResult<()> {
    let cmd = fs::read_to_string(filename)?;
    source(
        global_env,
        &Source::new(SourceType::File(Arc::from(filename)), Arc::from(cmd)),
        LanguageMode::Command,
        output,
        global_state,
        Background,
        is_module_root,
    )
}

/// `std::io::stdout()` as a `Clone`able owned writer, so `pup` can hand one copy to
/// its serializer thread and keep another for writing an error outcome itself.
#[derive(Clone)]
struct StdoutWriter;

impl Write for StdoutWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        std::io::stdout().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stdout().flush()
    }
}

/// `crush --pup`: reads a closure (and optionally its forwarded pipeline input) off
/// `source`, runs it, and writes its outcome to stdout -- see `pup_to`.
pub fn pup(
    env: Scope,
    source: impl Read + Send + 'static,
    global_state: &GlobalState,
) -> CrushResult<()> {
    pup_to(env, source, StdoutWriter, global_state)
}

/// Writes every warning reported since `already_sent` of them were (see `pup_to`) as
/// top-level `log` frames, returning the new count. Counted against
/// `GlobalState::warnings()`'s bounded log, so a closure reporting more warnings than
/// that log keeps (`$crush.warn.limit`) loses its oldest ones here too.
fn flush_pup_warnings(
    global_state: &GlobalState,
    already_sent: usize,
    destination: &mut dyn Write,
) -> CrushResult<usize> {
    let warnings = global_state.warnings();
    for warning in warnings.iter().skip(already_sent) {
        write_response_log(destination, warning)?;
    }
    Ok(warnings.len().max(already_sent))
}

/// Applies an incoming `JobControl` wire message (see Task 5 Step 8b / Task 6
/// Step 4b of the pup pull-based flow control plan) to every job this
/// process is currently running -- the same, direct `GlobalState` calls
/// `main.rs`'s own `terminate_pup_jobs` (run from the SIGTERM/SIGHUP handler)
/// makes, just triggered by the wire message instead of a caught signal.
/// Real signal delivery stays as an incidental, defense-in-depth fallback;
/// this is what makes job control actually work in the general (cross-user)
/// case, where a signal sent from outside this process can't reach it at all.
fn apply_job_control(jc: model::JobControl, global_state: &GlobalState) {
    let Some(action) = jc.action else { return };
    match action {
        model::job_control::Action::Terminate(_) => {
            for job in global_state.jobs() {
                let _ = global_state.terminate(job.id);
            }
        }
        model::job_control::Action::Pause(_) => {
            for job in global_state.jobs() {
                let _ = global_state.pause(job.id);
            }
        }
        model::job_control::Action::Resume(_) | model::job_control::Action::ResumeForeground(_) => {
            for job in global_state.jobs() {
                let _ = global_state.resume(job.id);
            }
        }
    }
}

/// `pup`'s real body, writing to an arbitrary `destination` (so tests can capture it).
///
/// The wire output is the same top-level frame sequence a native command's response
/// starts with (`NativeCommandResponse`, read back by
/// `serialization::read_pup_response`): zero or more `log` frames -- every warning the
/// closure reported before its outcome was known -- then exactly one terminal frame.
/// On success that's `ok`, followed by the closure's value via plain
/// `serialize_writer`; on *any* failure before a value was produced (an undecodable
/// request, a non-command value, the closure itself failing) it's `error`, carrying
/// the failure's own type and message -- and this still returns that `Err`, so the
/// process's own exit status reflects it too.
///
/// Exactly one of two threads writes the outcome, never both: the serializer thread,
/// once (and only if) the closure's value arrives, or -- only after that thread has
/// been joined and reported that it never wrote one -- this function itself. A failure
/// discovered only *after* the `ok` outcome has been written (e.g. a streamed value's
/// producer failing once the stream is already on the wire) can't be reported as a
/// second terminal frame; it's still returned as `Err`, so the reading side's
/// exit-status backstop reports it instead.
///
/// Warnings reported after the outcome has been written (e.g. while a streamed value
/// is still being produced) aren't forwarded: `serialize_writer`'s stream writers have
/// no source of `Log` frames to interleave yet.
pub fn pup_to<W: Write + Clone + Send + 'static>(
    env: Scope,
    source: impl Read + Send + 'static,
    destination: W,
    global_state: &GlobalState,
) -> CrushResult<()> {
    // Warnings already in the log before the closure even started (e.g. reported
    // while declaring builtins at startup) aren't the closure's own.
    let warnings_before = global_state.warnings().len();
    let outcome_written = Arc::new(AtomicBool::new(false));
    let result = pup_inner(
        env,
        source,
        destination.clone(),
        global_state,
        warnings_before,
        outcome_written.clone(),
    );
    if let Err(err) = &result {
        if !outcome_written.load(Ordering::SeqCst) {
            let mut destination = destination;
            // Tagged (`write_tagged`), not written straight to `destination`: once
            // `pup_inner`'s read of `source` has gotten past the initial marker+command
            // (see that function's own doc comment), *every* byte this process writes
            // back is expected to be a tagged `PupFrame`, from the very first one --
            // the long-lived "serializer" thread's own success path already does this
            // (building its whole outcome into an in-memory buffer first, then writing
            // it as a single tagged frame). This fallback path -- taken when the
            // closure fails *before ever producing a value*, so that thread never gets
            // this far itself -- used to write these two frames straight through,
            // untagged: harmless for a plain native-command response (which is never
            // tagged at all), but wrong here, where the reading side (`do`'s
            // "sudo:stdout", `$remote.exec`'s `run_remote`) always runs everything
            // through `spawn_detagging_pump` expecting tagged bytes from byte one.
            // Confirmed directly: `$remote.exec { throw ... }` (closure fails with no
            // value ever produced) decoded as "Corrupt pup frame: invalid wire type"
            // before this fix, once `$remote.exec`'s own read side was ever actually
            // tagged-aware (Task 7 of the pup pull-based flow control plan) -- not a
            // new bug this task introduced, just the first scenario to actually
            // exercise this already-broken fallback path end-to-end.
            let mut buf = Vec::new();
            flush_pup_warnings(global_state, warnings_before, &mut buf)?;
            write_response_error(&mut buf, err)?;
            write_tagged(&mut destination, &buf)?;
            destination.flush()?;
        }
    }
    result
}

fn pup_inner<W: Write + Clone + Send + 'static>(
    env: Scope,
    mut source: impl Read + Send + 'static,
    destination: W,
    global_state: &GlobalState,
    warnings_before: usize,
    outcome_written: Arc<AtomicBool>,
) -> CrushResult<()> {
    // The responder half of the live handshake `users.rs`'s `do`/`remote.rs`'s
    // `run_remote` each run as initiator (`negotiate_as_initiator`) before
    // writing anything else -- this must therefore be the very first thing
    // read/written on this connection too, before even the marker byte below,
    // or the two sides' byte streams desync from the start. Written to a
    // clone of `destination`, never `destination` itself: the real one is
    // still needed, whole, by the rest of this function (the success/error
    // paths further down each move it into their own long-lived writer), and
    // `W: Clone` exists for exactly this -- every clone ultimately writes
    // through to the same underlying sink (e.g. `StdoutWriter`'s real stdout),
    // so writing the handshake reply through a clone, synchronously, before
    // any of those later writes begin, is race-free.
    let mut neg_destination = destination.clone();
    negotiate_as_responder(&mut source, &mut neg_destination, PUP_SUPPORTED_LIVE_VERSIONS)?;

    // The marker byte `serialization::write_pup_command` writes ahead of
    // everything else, saying whether a forwarded pipeline-input value
    // follows the command -- the two are both read off this one connection in
    // sequence, and nothing else about the wire format (a length-prefixed pup
    // frame either way) distinguishes "empty forwarded input" from "no input
    // was forwarded at all". `users.rs`'s own `do` is the only caller that
    // ever sets the marker (`remote.rs`'s `exec`/`pexec` always send 0: SSH
    // remote exec doesn't forward pipeline input).
    let mut marker = [0u8; 1];
    source.read_exact(&mut marker)?;
    let has_input = marker[0] != 0;
    let cmd = deserialize_reader_sync(&mut source, &env)?;

    // From here on `source` carries tagged `PupFrame`s (see crush.proto):
    // the forwarded input's own value (if `has_input`), interleaved with
    // `StreamControl` for the *response*'s nested streams -- this process is
    // their sender, so an incoming one is a grant/cancel, routed to
    // `response_credit`, the response's own writer-side ledger -- and
    // `JobControl` (Task 5 Step 8b / Task 6 Step 4b): routed to this
    // process's own job-termination/pause/resume logic directly, the same
    // logic its SIGTERM/SIGHUP handler already calls (`install_pup_shutdown`
    // in main.rs), since `do`/`$remote.exec` cannot rely on a signal
    // reaching this process in the general, cross-user case. A single
    // thread permanently owns reading `source` from here on (see
    // `spawn_detagging_pump`'s own doc comment), so this keeps working for
    // the whole connection's life even once there's nothing left for the
    // data plane itself to read (e.g. forwarded input with no nested stream
    // at all).
    let response_credit = CreditSink::new();
    let apply_response_credit = response_credit.clone();
    let job_control_state = global_state.clone();
    // Registered so explicit termination (the wire `JobControl{terminate}`
    // message this process's long-lived read loop recognizes -- Task 5 Step
    // 8b/Task 6 Step 4b) can also stop requesting more of any nested stream
    // *this* process is still reading as part of the forwarded input -- the
    // read-side counterpart to `response_credit`'s own `cancel_all` below
    // (see `deserialize_reader_with_control`'s own doc comment for why
    // these two are complementary, not redundant: one is about streams this
    // process reads, the other about streams it sends).
    let input_context = ResponseContext::new(global_state.clone(), None, None);
    let terminate_response_credit = response_credit.clone();
    let terminate_input_context = input_context.clone();
    // Released -- `response_credit.cancel_all()` -- the moment this process
    // knows it will never read another frame off `source` again, whether
    // that's a clean `Eof` (the peer closed its own end) or a real error:
    // without this, a pump still blocked in `Credit::acquire`, waiting for a
    // grant the peer can now never send, orphans this whole process forever
    // (confirmed live: a request for an uncredited stream, followed by
    // closing the peer's own stdin, left the process running indefinitely).
    let disconnect_response_credit = response_credit.clone();
    let piped = spawn_detagging_pump(
        source,
        None,
        move |sc: model::StreamControl| apply_response_credit.apply(&sc),
        move |jc: model::JobControl| {
            // `apply_job_control` first, unconditionally: this closure runs on
            // `spawn_detagging_pump`'s own thread, the one thread that both
            // feeds `piped` (the forwarded-input reader's own source) and
            // would otherwise be needed to keep this exchange's own control
            // traffic flowing -- terminating the job itself never depends on
            // that thread doing anything further, so it's safe (and, for the
            // job to actually stop promptly, important) to do first.
            apply_job_control(jc, &job_control_state);
            if matches!(jc.action, Some(model::job_control::Action::Terminate(_))) {
                terminate_response_credit.cancel_all();
                // `request_finish_exchange`, never the blocking
                // `finish_exchange`: this *is* the thread that feeds
                // `input_context`'s own exchange its bytes (via `piped`) --
                // blocking it on `finish_exchange`'s own `done.recv()` would
                // deadlock, since that can only resolve once this thread goes
                // back to reading `source` and feeding `piped`, which it
                // can't do while blocked here. Confirmed directly as a real
                // hang during this plan's own final review, not just a
                // theoretical risk.
                terminate_input_context.request_finish_exchange();
            }
        },
        Box::new(move || disconnect_response_credit.cancel_all()),
    )?;

    // The forwarded input's own nested streams (if any) are read credited:
    // every `StreamControl` this process's own reader needs to emit for them
    // travels the *opposite* pipe (`destination`, the response's own pipe),
    // merged with the response's own data by the relay thread below.
    let (input_credit_sender, input_credit_receiver) = unbounded::<model::StreamControl>();
    let input = if has_input {
        // No child of its own to kill on a credit violation here (see the
        // design doc's "What 'tear down' means" section) -- the universal
        // "stop participating" response already happens via the error every
        // open stream's handle is failed with; nothing further to do.
        immediate_pipeline_value(deserialize_reader_with_control(
            piped,
            &env,
            Some(&input_context),
            input_credit_sender,
            None,
        )?)
    } else {
        drop(input_credit_sender);
        empty_channel()
    };
    // Relays this process's own emitted grants for the forwarded input's
    // nested streams onto `extra` -- what the response's own long-lived
    // writer (below) interleaves with the response data it's otherwise
    // writing. Ends on its own once every sender of `input_credit_receiver`
    // is gone (every forwarded-input stream this process reads has ended or
    // was never credited at all).
    let (extra_sender, extra_receiver) = unbounded::<Vec<u8>>();
    thread::Builder::new().name("pup-relay".to_string()).spawn(move || {
        for sc in input_credit_receiver.iter() {
            let frame = model::PupFrame {
                body: Some(model::pup_frame::Body::StreamControl(sc)),
            };
            if extra_sender.send(frame.encode_length_delimited_to_vec()).is_err() {
                return;
            }
        }
    })?;

    match cmd {
        Value::Command(cmd) => {
            let (snd, recv) = pipe();

            // Spawned before the job runs, not after: a streamed value's producer
            // needs this draining it concurrently, or it blocks on its own bounded
            // channel and the job never finishes. Returns whether it wrote the `ok`
            // outcome (i.e. whether the closure's value ever arrived at all).
            let serializer_state = global_state.clone();
            let serializer_handle: JoinHandle<CrushResult<bool>> = thread::Builder::new()
                .name("serializer".to_string())
                .spawn(move || {
                    let mut destination = destination;
                    // Relays the forwarded input's own credit grants (see
                    // `recv_relaying_extra`'s own doc comment) straight to the wire
                    // while still waiting for the closure's result -- not after, which
                    // is what used to make this deadlock unconditionally whenever the
                    // closure's own result depended on first reading from that input
                    // (`count`, `sum`, `sort`, even just `head 1`): the credit those
                    // reads need could never reach the wire while nothing drained
                    // `extra_receiver` until this call returned.
                    let Ok(val) = recv.recv_relaying_extra(Some(&extra_receiver), &mut destination) else {
                        return Ok(false);
                    };
                    // The outcome (zero or more `log` frames, then the `ok`
                    // marker) is built into an in-memory buffer first, then
                    // written as a single tagged frame -- the response's own
                    // framing is tagged from its very first byte, exactly
                    // like the request's is on the other end (see
                    // `write_pup_command`'s own marker byte there), since
                    // `do`'s own reader expects tagged `PupFrame`s for the
                    // whole connection, not just from some point onward.
                    let mut buf = Vec::new();
                    flush_pup_warnings(&serializer_state, warnings_before, &mut buf)?;
                    outcome_written.store(true, Ordering::SeqCst);
                    write_native_response(Ok(Value::Empty), &mut buf)?;
                    write_tagged(&mut destination, &buf)?;
                    // The closure's own result value, tagged and credited --
                    // any nested stream in it is sent only as far as `do`
                    // asks (its own grants routed here via `response_credit`)
                    // -- then keeps `destination` open for the life of the
                    // connection, interleaving `extra` (the forwarded
                    // input's own credit, relayed above) with the value's
                    // own nested-stream frames. `run_mux`'s own internal
                    // flushing covers what the old, separate `flush_handle`
                    // used to.
                    write_long_lived(Some(val), destination, &response_credit, extra_receiver)?;
                    Ok(true)
                })?;

            let job = Job::new(
                vec![CommandInvocation::new(
                    ValueDefinition::Value(
                        Value::Command(cmd.clone()),
                        Source::new(Input, Arc::from("")),
                    ),
                    Source::new(Input, Arc::from("")),
                    vec![],
                    &env,
                )],
                Source::new(Input, Arc::from("")),
                false,
            );

            let job_context = JobContext::new(
                input,
                snd.clone(),
                env.clone(),
                global_state.clone(),
                Background,
            );
            let job_id = job_context.handle.id();
            // `Job::eval` alone doesn't report the closure's own failure: its last
            // stage runs on a thread of its own, and with `snd` being a pipeline sender
            // (see `Job::eval`'s own join rule) that thread is left for whoever owns
            // the job to join -- here, `join_job` below, which is what surfaces e.g. a
            // `throw` as this function's own `Err`.
            let job_result = job
                .eval(job_context)
                .and_then(|_| global_state.threads().join_job(job_id));
            // Every sender of the closure's value is gone once the job has been
            // joined, except this one: dropped now so a closure that failed without
            // ever sending a value lets the serializer's `recv` see a disconnect,
            // rather than wait forever (the hang this used to be).
            drop(snd);
            let value_sent = match serializer_handle.join() {
                Ok(res) => res?,
                Err(_) => return error("pup: serializer thread panicked"),
            };
            global_state.threads().join(global_state.printer());
            job_result?;
            if !value_sent {
                return command_error("The closure finished without producing a value");
            }
            Ok(())
        }

        v => command_error(format!(
            "Expected a command, but found value of type `{}`",
            v.value_type().brief()
        )),
    }
}

/// Hidden `crush --native-test-fixture <scenario>` CLI mode (see
/// `main.rs`'s `Mode::NativeFixture`). This is *not* a real native command --
/// the real targets (`ping`, `procs`) don't exist yet -- it exists purely so
/// later tasks' tests have an actual, separately-spawned process to exercise
/// the native-command wire protocol (`write_native_request`/
/// `read_native_request`/`write_native_response`/`read_native_response`,
/// plus the restricted-deserialization variant) against end-to-end, rather
/// than only ever round-tripping those functions in-memory within a single
/// test process. Mirrors `pup` above: reads a request off stdin, writes a
/// response to stdout, and -- same reason `write_native_response` itself
/// never writes the success value -- any `Ok` result value is written
/// separately afterward via `serialize_native_response_value`, since that needs an owned
/// destination to support a real streaming result.
///
/// `scenario` selects the canned behavior:
/// - `"echo"`: responds `Ok` with the input value if one was forwarded,
///   otherwise the arguments struct it was given, unchanged -- so both the
///   arguments-only and forwarded-input paths are exercisable.
/// - `"restricted-echo"`: same as `"echo"`, but reads the request via the
///   setuid-safe `read_native_request_restricted` instead of the plain one,
///   to exercise that allowlist/size-cap end-to-end from a real spawned
///   process.
/// - `"encode-request"`: not a native command at all, but the client-side
///   helper `"restricted-echo"`'s test needs -- reads a `$pup.to` stream off
///   stdin and writes it back out as a raw, handshake-less native request
///   (`write_native_request`, arguments only, no input) with *no* allowlist
///   check of its own, so a test can hand `"restricted-echo"` a request its
///   real client-side argument binding would never have produced.
/// - `"fail"`: responds `Err(command_error("fixture failure"))` and exits
///   the process non-zero.
/// - `"crash"`: exits the process immediately via `std::process::exit(1)`
///   without writing anything, to exercise the "native command exited
///   without a response" path on the reading side.
/// - `"echo-then-exit-nonzero"`: responds `Ok` with the arguments struct,
///   exactly like `"echo"`, then exits the process with status 5 anyway --
///   exercising the exit-status backstop overriding an already-delivered,
///   apparently successful atomic value.
/// - `"log-then-echo"`: writes two top-level `NativeCommandResponse{log}` frames
///   before an `"echo"`-style `Ok` response, to exercise `Log` -> `Warning`
///   conversion (and its `command`/`source` attribution) for an atomic response.
/// - `"stream-with-log"`: responds with a two-row table stream with a `Log` frame
///   between the rows, then exits cleanly.
/// - `"stream-error-then-exit-nonzero"`: responds with a table stream of one row,
///   then a structured `Error{InvalidData}` frame, then exits with status 3 -- the
///   structured error must win over the exit status.
/// - `"stream-then-crash"`: responds with a table stream of one row, then exits
///   with status 4 without any terminal frame at all -- the exit-status backstop's
///   streaming case.
/// - `"sleep"`: never returns on its own -- blocks forever (a `SIGKILL`-only
///   death) so Task 11's own termination golden test has a real, separately
///   spawned process that's still alive to confirm is actually gone after
///   `terminate`, rather than racing against the scenario naturally finishing
///   on its own. Deliberately just blocks the thread directly, rather than
///   reading from its own stdin until EOF: crush's own calling side always
///   closes its copy of the child's stdin once the request (and any forwarded
///   input) is fully written (see `NativeCommand::eval`), so a stdin read
///   would see a clean EOF almost immediately and return instead of actually
///   blocking -- this needs something that blocks regardless of what the
///   caller does with its own end of the pipe.
/// - `"error-before-handshake"`: never negotiates; writes a structured
///   `Error{InvalidData, "fixture hardening failure"}` response where the
///   handshake reply belongs, then exits 1 -- what a real native binary's
///   `report_hardening_failure` does. The structured error must surface as is.
/// - `"crash-before-handshake"`: never negotiates; exits 7 without writing
///   anything -- the exit-status backstop must still report that status rather
///   than a bare "bad handshake" error.
///
/// The one-integer-column table every `stream-*` `native_fixture` scenario
/// hand-writes its frames against.
fn fixture_columns() -> Vec<ColumnType> {
    vec![ColumnType::new("n", ValueType::Integer, "a fixture value.")]
}

pub fn native_fixture(scenario: &str, global_state: &GlobalState) -> CrushResult<()> {
    // Unused for now -- kept for signature symmetry with `pup`/`file`/`string`
    // above, all of which take `&GlobalState`, and in case a future scenario
    // needs it (e.g. to report a warning via `global_state.printer()`).
    let _ = global_state;
    let env = Scope::create_root();

    // Every scenario below except `"restricted-echo"` now has to negotiate
    // first, matching what a real native command binary does
    // (`negotiate_restricted_protocol_version` in `native-procs`/
    // `native-threads`/`native-ping`/`native-fault`'s own `main.rs`):
    // `NativeCommand::eval` (Task 7) always sends its own `ProtocolSupported`
    // frame and waits for a reply *before* writing the real request, for
    // every native command it execs -- every scenario here is reached that
    // way (via the discovered `$io.ping` fixture `.exec`, see that file's own
    // doc comment), except `"restricted-echo"`. Run here, once, before the
    // scenario match, rather than repeated inside each arm -- including
    // `"crash"`/`"fail"`, which read no real request at all, and `"sleep"`,
    // which never reads or writes anything else afterward: all three still
    // need to complete this handshake first, so the real initiator's own
    // negotiation succeeds and moves on to the request/response phase, where
    // the behavior each of them actually exists to exercise (a crash with no
    // response, a top-level error with no response, an unresponsive child) is
    // exactly the same as it was before this handshake existed -- see
    // `tests/native_command_terminate_kills_child.crush`'s own comment for
    // why `"sleep"` specifically depends on reaching that same point.
    //
    // `"restricted-echo"` is the one exception: `tests/
    // native_command_setuid_restriction_rejects_disallowed_input.crush` spawns
    // it directly (`cmd $crush_bin --native-test-fixture restricted-echo`,
    // never through `NativeCommand::eval`/`$io.ping` at all) and feeds it a
    // raw request from `"encode-request"` with no handshake prefix, deliberately
    // bypassing every bit of client-side plumbing to test
    // `read_native_request_restricted`'s own rejection logic as a real,
    // separately spawned process -- see that test's own top comment.
    // Negotiating first there would just desync that request stream
    // instead of exercising anything this handshake itself is about.
    //
    // `"error-before-handshake"`/`"crash-before-handshake"` are the other two
    // exceptions, by design: they stand in for a real native binary failing
    // before it can negotiate at all (native-procs'/native-threads'/
    // native-ping's own `report_hardening_failure`, which runs before anything
    // reads stdin), so they must not negotiate either.
    //
    // `"encode-request"` isn't a native command at all (it's the client-side
    // encoder `"restricted-echo"`'s test pipes into it), so it has no handshake
    // to take part in.
    if !matches!(
        scenario,
        "restricted-echo" | "encode-request" | "error-before-handshake" | "crash-before-handshake"
    ) {
        negotiate_as_responder(&mut std::io::stdin(), &mut std::io::stdout(), PUP_SUPPORTED_LIVE_VERSIONS)?;
    }

    match scenario {
        "error-before-handshake" => {
            // Exactly what `report_hardening_failure` writes: a structured
            // error response, then a nonzero exit, with stdin never read.
            write_native_response(data_error("fixture hardening failure"), &mut std::io::stdout())?;
            std::io::stdout().flush()?;
            std::process::exit(1);
        }

        "crash-before-handshake" => {
            std::process::exit(7);
        }

        "echo" => {
            let (arguments, input) = read_native_request(std::io::stdin(), &env)?;
            let value = input.unwrap_or(arguments);
            write_native_response(Ok(value.clone()), &mut std::io::stdout())?;
            serialize_native_response_value(value, std::io::stdout())?.join()
        }

        "restricted-echo" => {
            let (arguments, input) = read_native_request_restricted(std::io::stdin(), &env)?;
            let value = input.unwrap_or(arguments);
            write_native_response(Ok(value.clone()), &mut std::io::stdout())?;
            serialize_native_response_value(value, std::io::stdout())?.join()
        }

        "encode-request" => {
            let mut src: Box<dyn Read + Send> = Box::new(std::io::stdin());
            read_file_preamble(&mut src)?;
            let compression = read_format_header(&mut src)?;
            let value = deserialize_reader(wrap_compressed_reader(src, compression)?, &env)?;
            let mut out = std::io::stdout();
            write_native_request(value, false, &mut out)?;
            out.flush()?;
            Ok(())
        }

        "fail" => {
            write_native_response(command_error("fixture failure"), &mut std::io::stdout())?;
            command_error("fixture failure")
        }

        "crash" => {
            std::process::exit(1);
        }

        "sleep" => loop {
            std::thread::sleep(std::time::Duration::from_secs(3600));
        },

        "echo-then-exit-nonzero" => {
            let (arguments, _) = read_native_request(std::io::stdin(), &env)?;
            write_native_response(Ok(arguments.clone()), &mut std::io::stdout())?;
            serialize_native_response_value(arguments, std::io::stdout())?.join()?;
            // `process::exit` skips `stdout`'s own buffered-writer flush.
            std::io::stdout().flush()?;
            std::process::exit(5);
        }

        "log-then-echo" => {
            let (arguments, _) = read_native_request(std::io::stdin(), &env)?;
            let mut stdout = std::io::stdout();
            for (message, level) in [
                ("fixture top-level log", model::LogLevel::Info),
                ("fixture second top-level log", model::LogLevel::Debug),
            ] {
                write_length_delimited(
                    &mut stdout,
                    &model::NativeCommandResponse {
                        outcome: Some(model::native_command_response::Outcome::Log(model::Log {
                            message: message.to_string(),
                            level: level as i32,
                        })),
                    },
                )?;
            }
            write_native_response(Ok(arguments.clone()), &mut stdout)?;
            serialize_native_response_value(arguments, stdout)?.join()
        }

        "stream-with-log" => {
            let _ = read_native_request(std::io::stdin(), &env)?;
            let mut stdout = std::io::stdout();
            write_native_response(Ok(Value::Empty), &mut stdout)?;
            write_table_stream_header(&mut stdout, &fixture_columns())?;
            write_table_row_frame(&mut stdout, &Row::new(vec![Value::from(1i128)]))?;
            write_length_delimited(
                &mut stdout,
                &model::TableStreamFrame {
                    body: Some(model::table_stream_frame::Body::Log(model::Log {
                        message: "fixture mid-stream log".to_string(),
                        level: model::LogLevel::Warning as i32,
                    })),
                },
            )?;
            write_table_row_frame(&mut stdout, &Row::new(vec![Value::from(2i128)]))
        }

        "stream-error-then-exit-nonzero" => {
            let _ = read_native_request(std::io::stdin(), &env)?;
            let mut stdout = std::io::stdout();
            write_native_response(Ok(Value::Empty), &mut stdout)?;
            write_table_stream_header(&mut stdout, &fixture_columns())?;
            write_table_row_frame(&mut stdout, &Row::new(vec![Value::from(1i128)]))?;
            write_length_delimited(
                &mut stdout,
                &model::TableStreamFrame {
                    body: Some(model::table_stream_frame::Body::Error(model::Error {
                        code: "InvalidData".to_string(),
                        message: "fixture mid-stream error".to_string(),
                    })),
                },
            )?;
            stdout.flush()?;
            std::process::exit(3);
        }

        "stream-then-crash" => {
            let _ = read_native_request(std::io::stdin(), &env)?;
            let mut stdout = std::io::stdout();
            write_native_response(Ok(Value::Empty), &mut stdout)?;
            write_table_stream_header(&mut stdout, &fixture_columns())?;
            write_table_row_frame(&mut stdout, &Row::new(vec![Value::from(1i128)]))?;
            stdout.flush()?;
            std::process::exit(4);
        }

        other => command_error(format!(
            "Unknown native-test-fixture scenario `{}`",
            other
        )),
    }
}

pub fn string(
    global_env: &Scope,
    command: &str,
    initial_mode: LanguageMode,
    output: &ValueSender,
    global_state: &GlobalState,
    job_type: JobType,
    is_module_root: bool,
) -> CrushResult<()> {
    source(
        global_env,
        &Source::new(Input, Arc::from(command)),
        initial_mode,
        output,
        global_state,
        job_type,
        is_module_root,
    )
}

fn source(
    global_env: &Scope,
    command: &Source,
    initial_mode: LanguageMode,
    output: &ValueSender,
    global_state: &GlobalState,
    job_type: JobType,
    is_module_root: bool,
) -> CrushResult<()> {
    let jobs = global_state
        .parser()
        .parse(command, &global_env, initial_mode)?;
    // Ordinary execution, never a module file being lazily loaded -- no sibling names
    // from module discovery apply here (see `ValidationContext::known_module_siblings`'s
    // own doc comment; `crate::modules::load_command_file` calls `validate()` directly,
    // not through here, and passes its own real sibling list).
    let jobs = crate::lang::validate::validate(jobs, global_env, is_module_root, &[])?;
    let last_idx = jobs.len().saturating_sub(1);
    for (idx, job_definition) in jobs.iter().enumerate() {
        // Only the final statement's value (or an earlier `return` -- see
        // `global_env.is_stopped()` below) is this call's own result; every other
        // statement's value is irrelevant and must not be forwarded to `output`. The
        // old code sent *every* statement's value onto the same shared, bounded(1)
        // `output` sender, which deadlocked once a third statement tried to send with
        // nothing ever having drained the first two (see
        // tests/source_three_statements.crush). `GlobalState::eval_statement` is the
        // same "last statement, or discard" dispatch `Closure::eval_inner` and
        // `JobListDefinition::eval` already use for the same reason; `output` is passed
        // straight through unchanged (same as before) so the final statement's own
        // `is_pipeline()`-ness is still accurate -- `eval_statement` only ever
        // substitutes anything for an earlier, discarded statement.
        let last = idx == last_idx;
        let job_context = JobContext::new(
            empty_channel(),
            output.clone(),
            global_env.clone(),
            global_state.clone(),
            job_type,
        );
        global_state.eval_statement(job_definition, job_context, last)?;

        if global_env.is_stopped() {
            break;
        }
    }
    Ok(())
}


#[cfg(test)]
mod pup_tests {
    use super::*;
    use crate::lang::any_sequence::AnySequence;
    use crate::lang::any_str::AnyStr;
    use crate::lang::command::OutputType::Unknown;
    use crate::lang::command::{Command, CrushCommand};
    use crate::lang::pipe::streams;
    use crate::lang::serialization::{
        ResponseContext, SharedBuf, read_pup_response, serialize_writer, serialize_writer_sync,
    };
    use crate::lang::state::contexts::CommandContext;
    use crate::lang::state::global_state::RunMode;
    use crate::lang::state::warning::Warning;
    use std::io::Cursor;
    use std::time::Duration;

    /// A native command, built directly (no parser, and so no dependency on
    /// any builtin being declared in a bare `Scope::create_root()` -- see
    /// `pup_to_tears_down_the_exchange_when_the_request_side_oversends_a_forwarded_stream`'s
    /// own doc comment): drains its own forwarded pipeline input the same
    /// way `count`/`schedule` would, propagating whatever error ends the
    /// stream (a real credit violation, in that test) as its own failure.
    fn drain_forwarded_input(context: CommandContext) -> CrushResult<()> {
        // Deliberately delayed: the dispatcher's own per-stream credit ledger
        // tops up by `CREDIT_TOP_UP` every time a *reader* has actually
        // consumed that many rows (the pull model's own, legitimate
        // mechanism -- see `stream_mux::Dispatcher::flush`), regardless of
        // whether a real peer ever sees the resulting `RequestRows` message.
        // If this reads concurrently with the background dispatcher thread
        // decoding the test's own deliberately-oversized, pre-buffered flood,
        // the two race: a reader keeping pace with decoding can keep topping
        // up credit indefinitely, so no finite oversend is guaranteed to
        // violate. Waiting here first gives the dispatcher thread -- pure,
        // fast CPU work, no I/O to block on -- plenty of time to decode the
        // whole flood (and so hit the violation) before this ever calls
        // `recv()` and could grant it any more.
        std::thread::sleep(std::time::Duration::from_millis(200));
        // The stream to drain is nested in a one-field struct, not the whole
        // input itself -- see the test's own comment on why a *nested*
        // stream is what actually gets credited.
        match context.input.recv()? {
            Value::Struct(s) => match s.get("x") {
                Some(Value::TableInputStream(stream)) => loop {
                    stream.recv()?;
                },
                other => error(format!("expected a nested table stream, got {:?}", other.map(|v| v.value_type()))),
            },
            other => context.output.send(other),
        }
    }

    fn global_state() -> GlobalState {
        let (printer, _handle) = crate::lang::printer::noop();
        GlobalState::new(printer, RunMode::NonInteractive, Scope::create_root()).unwrap()
    }

    /// The bytes a real initiator (`negotiate_as_initiator`) sends as the very
    /// first thing on the wire -- a `ProtocolSupported` frame naming this
    /// binary's own `PUP_SUPPORTED_LIVE_VERSIONS`. `pup_inner` now always
    /// negotiates first (`negotiate_as_responder`), before reading the marker
    /// byte/command below, so every hand-built `source` in this module has to
    /// start with this, matching a real initiator -- the same way Task 3's own
    /// `pup_negotiation_tests` build a real handshake rather than guessing at
    /// its wire bytes.
    fn handshake_prefix() -> Vec<u8> {
        let mut bytes = Vec::new();
        crate::lang::serialization::write_protocol_supported(&mut bytes, crate::lang::serialization::PUP_SUPPORTED_LIVE_VERSIONS)
            .unwrap();
        // ...followed by the `FormatHeader{NONE}` a real initiator always
        // writes once its offer is accepted (see `negotiate_as_initiator`).
        crate::lang::serialization::write_format_header(&mut bytes, model::format_header::Compression::None)
            .unwrap();
        bytes
    }

    /// A pup request whose "command" is `value`, with no forwarded input --
    /// preceded by `handshake_prefix()`, since `pup_inner` always negotiates
    /// before reading this.
    fn request(value: Value) -> Cursor<Vec<u8>> {
        let mut bytes = handshake_prefix();
        bytes.push(0u8);
        serialize_writer_sync(value, &mut bytes).unwrap();
        Cursor::new(bytes)
    }

    /// Unwraps `pup_to`'s own tagged framing (see that function's fallback-path
    /// doc comment for why it's tagged at all, from its very first byte, exactly
    /// like its success path): `bytes` is expected to be the handshake reply
    /// `negotiate_as_responder` now always writes first (a raw, untagged
    /// `ProtocolNegotiationResult` frame -- skipped here, since every hand-built
    /// `source` in this module now starts with a real `ProtocolSupported` frame
    /// via `handshake_prefix`, so this reply is always there), followed by
    /// exactly one tagged `PupFrame{data}` frame, whose own `data` is what
    /// callers below actually want to decode further.
    fn untagged(bytes: &[u8]) -> Vec<u8> {
        let mut source = Cursor::new(bytes.to_vec());
        crate::lang::serialization::read_protocol_selected(&mut source).unwrap();
        match crate::lang::serialization::read_tagged_frame(&mut source, None).unwrap() {
            crate::lang::serialization::TaggedFrame::Data(data) => data,
            crate::lang::serialization::TaggedFrame::StreamControl(_) => {
                panic!("expected a tagged Data frame, got a StreamControl frame")
            }
            crate::lang::serialization::TaggedFrame::JobControl(_) => {
                panic!("expected a tagged Data frame, got a JobControl frame")
            }
            crate::lang::serialization::TaggedFrame::Eof => {
                panic!("expected a tagged Data frame, got a clean EOF")
            }
        }
    }

    fn first_frame(bytes: &[u8]) -> model::NativeCommandResponse {
        let mut source = Cursor::new(untagged(bytes));
        crate::lang::serialization::read_length_delimited::<model::NativeCommandResponse>(&mut source, None)
            .unwrap()
            .expect("pup should have written a top-level frame")
    }

    #[test]
    fn pup_writes_a_top_level_error_frame_on_failure_before_producing_any_value() {
        let state = global_state();
        let out = SharedBuf::new();
        let result = pup_to(Scope::create_root(), request(Value::from(7i128)), out.clone(), &state);
        assert!(result.is_err(), "pup should still return the failure itself");
        match first_frame(&out.take()).outcome {
            Some(model::native_command_response::Outcome::Error(e)) => {
                assert_eq!(e.code, "InvalidArgument");
                assert_eq!(e.message, "Expected a command, but found value of type `integer`");
            }
            other => panic!("expected an error outcome, got {:?}", other),
        }
    }

    #[test]
    fn pup_writes_a_top_level_error_frame_for_an_undecodable_request() {
        let state = global_state();
        let out = SharedBuf::new();
        // A real handshake, successfully negotiated, followed by nothing at
        // all -- the undecodable part this test is actually about is the
        // (missing) marker byte/command *after* negotiation, not the
        // handshake itself.
        assert!(pup_to(Scope::create_root(), Cursor::new(handshake_prefix()), out.clone(), &state).is_err());
        assert!(matches!(
            first_frame(&out.take()).outcome,
            Some(model::native_command_response::Outcome::Error(_))
        ));
    }

    #[test]
    fn pup_flushes_queued_warnings_as_log_frames_before_its_error_outcome() {
        let state = global_state();
        // Already in the log before pup starts -- not the closure's own, not forwarded.
        state.report_warning(Warning::new("startup noise", None, None));
        let out = SharedBuf::new();
        let reader = global_state();
        // Reported while pup is running (here: as it reads its request), i.e. after
        // its starting snapshot of the warning log -- the same as one the closure
        // itself reports before its outcome is known.
        struct WarnOnRead(GlobalState, Cursor<Vec<u8>>, bool);
        impl Read for WarnOnRead {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if !self.2 {
                    self.2 = true;
                    self.0.report_warning(Warning::new("from the run", None, None));
                }
                self.1.read(buf)
            }
        }
        let source = WarnOnRead(state.clone(), request(Value::from(7i128)), false);
        assert!(pup_to(Scope::create_root(), source, out.clone(), &state).is_err());
        let context = ResponseContext::new(reader.clone(), None, None);
        assert!(read_pup_response(Cursor::new(untagged(&out.take())), &Scope::create_root(), &context, None).is_err());
        assert!(context.saw_structured_error());
        let messages: Vec<String> = reader.warnings().iter().map(|w| w.message().to_string()).collect();
        assert_eq!(messages, vec!["from the run".to_string()]);
    }

    /// The end-to-end counterpart to `stream_mux`'s own
    /// `a_frame_beyond_granted_credit_is_a_violation_detected_before_further_reads`:
    /// a request side that forwards a nested stream and then oversends it should
    /// tear the whole exchange down with the same credit-violation error, not be
    /// quietly tolerated or echoed onward.
    ///
    /// The forwarded input's own frames are built with the ordinary, *uncredited*
    /// `serialize_writer` (a real `table_input_stream`, 64 rows -- more than
    /// `stream_mux::INITIAL_CREDIT`, 32) and handed over as a single tagged
    /// `PupFrame{data}` blob: `Dispatcher::push`'s own per-row credit check
    /// doesn't care how many bytes physically arrived in one read versus many,
    /// only how many rows have been *decoded* so far, so this still trips the
    /// same violation a real, adversarially-credited sender would, without this
    /// test needing its own from-scratch credit-respecting (or -violating) pump.
    /// The remote closure (`{count}`) has to actually read the forwarded stream
    /// for `pup_to` to observe the violation as its own failure at all: the
    /// background dispatcher thread fails the stream's handle the instant it
    /// decodes the 33rd row, well before the closure's own job even starts, and
    /// that failure only surfaces once something reads from it.
    #[test]
    fn pup_to_tears_down_the_exchange_when_the_request_side_oversends_a_forwarded_stream() {
        let state = global_state();
        let env = Scope::create_root();

        // `Scope::create_root()` here is crush-lang's own bare root -- no
        // builtin is declared in it at all (those all live in `crush`'s own
        // `src/builtins`), so the remote "closure" is built directly as a
        // native command instead of parsed from script text that would
        // otherwise need one (`count`, say) to actually read its own
        // forwarded pipeline input.
        let cmd: Command = <dyn CrushCommand>::command(
            drain_forwarded_input,
            true,
            true,
            AnySequence::Borrowed(&[AnyStr::Borrowed("global"), AnyStr::Borrowed("test")]),
            "test",
            "drains its own forwarded input",
            None::<&str>,
            Unknown,
            AnySequence::Borrowed(&[]),
            None,
            None,
        );
        env.declare("test", Value::Command(cmd.clone())).unwrap();

        // Nested in a one-field struct, not the whole forwarded value itself:
        // only a *nested* stream is ever credited -- a bare top-level stream
        // isn't (there's only ever one, so the transport's own backpressure
        // already suffices, see the design doc's "Scope" section) -- and
        // `do`'s own real `write_long_lived`/`begin_long_lived_write` always
        // sends *even* a bare top-level stream value through this same
        // nested-`StreamRef` path rather than `serialize_writer`'s optimized
        // top-level shape, for exactly this reason (see that function's own
        // doc comment) -- so this test's own hand-built frames have to match
        // that shape to exercise the same credit this task's real callers do.
        let (output, input_stream) = streams(vec![ColumnType::new("value", ValueType::Integer, "")]).unwrap();
        thread::spawn(move || {
            for i in 0..64i128 {
                let _ = output.send(Row::new(vec![Value::from(i)]));
            }
        });
        let raw = SharedBuf::new();
        let forwarded = Value::Struct(crate::lang::data::r#struct::Struct::new(
            vec![("x", Value::TableInputStream(Arc::new(input_stream)))],
            None,
        ));
        serialize_writer(forwarded, raw.clone()).unwrap().join().unwrap();
        let raw_bytes = raw.take();

        // Assembled exactly as a real initiator would: the handshake, then
        // `write_pup_command` + the tagged, long-lived phase's own framing --
        // the marker byte, the command, then the forwarded input's own
        // declaration and every one of its rows as a single tagged
        // `PupFrame{data}` frame -- more of it than the sender was ever
        // granted.
        let mut source = handshake_prefix();
        source.push(1u8);
        serialize_writer_sync(Value::Command(cmd), &mut source).unwrap();
        write_tagged(&mut source, &raw_bytes).unwrap();

        let out = SharedBuf::new();
        let result = pup_to(env, Cursor::new(source), out.clone(), &state);
        let err = result.expect_err("pup_to should report the credit violation as its own failure");
        assert!(
            err.message().contains("protocol violation"),
            "expected the credit-violation error specifically, got: {}",
            err.message()
        );
    }

    /// A native command, built the same way `drain_forwarded_input` above is:
    /// returns a struct holding an *unbounded*, entirely uncredited nested
    /// stream (nothing in `pup_to_releases_a_blocked_response_pump_on_wire_terminate`
    /// below ever grants it any credit at all) -- the exact shape that, before
    /// Finding A's fix, orphaned `crush --pup` forever: its own pump blocks in
    /// `Credit::acquire`, waiting for a grant that was never coming, with
    /// nothing to ever release it.
    fn return_unbounded_stream(context: CommandContext) -> CrushResult<()> {
        let (output, input_stream) = streams(vec![ColumnType::new("value", ValueType::Integer, "")]).unwrap();
        thread::spawn(move || {
            let mut i = 0i128;
            loop {
                if output.send(Row::new(vec![Value::from(i)])).is_err() {
                    return;
                }
                i += 1;
            }
        });
        context.output.send(Value::Struct(crate::lang::data::r#struct::Struct::new(
            vec![("x", Value::TableInputStream(Arc::new(input_stream)))],
            None,
        )))
    }

    /// Finding A, reproduced and fixed: a pump blocked waiting for credit that
    /// will never come must be released -- not orphan the process forever --
    /// once this side learns (via an explicit wire `JobControl{terminate}`,
    /// here, mirroring the reviewer's own live repro) that no one will ever
    /// grant it any. `write_long_lived`'s own "x" pump, serializing
    /// `return_unbounded_stream`'s result, blocks in `Credit::acquire`
    /// immediately -- this test's `source` never sends a single
    /// `StreamControl{request_rows}` -- so if `response_credit.cancel_all()`
    /// (wired to the wire-terminate path, and to a clean/erroring disconnect of
    /// the control pump, in `pup_inner`) didn't run, `pup_to` would simply
    /// never return. The assertion that matters here is the bound itself, not
    /// `pup_to`'s own particular `Ok`/`Err`: either outcome is fine, as long as
    /// it comes back promptly.
    ///
    /// The connection stays open (via `BlockAfter`) until this test releases
    /// it, deliberately *not* reaching a clean `Eof` on its own: fix round 2's
    /// own first version of this test ended `source` right after the
    /// `Terminate` frame, which meant `spawn_detagging_pump`'s own
    /// `on_disconnect` (unconditional on *any* pump exit, not just an
    /// explicit `Terminate`) could independently call
    /// `response_credit.cancel_all()` on that same, immediately-following
    /// `Eof` -- papering over `on_job`'s own `Terminate` handling entirely.
    /// Confirmed directly: that version still passed with `on_job`'s own
    /// `cancel_all()` call removed outright. Blocking here instead isolates
    /// what this test is actually named for.
    #[test]
    fn pup_to_releases_a_blocked_response_pump_on_wire_terminate() {
        let state = global_state();
        let env = Scope::create_root();

        let cmd: Command = <dyn CrushCommand>::command(
            return_unbounded_stream,
            true,
            true,
            AnySequence::Borrowed(&[AnyStr::Borrowed("global"), AnyStr::Borrowed("test")]),
            "test",
            "returns a struct with an unbounded, uncredited nested stream",
            None::<&str>,
            Unknown,
            AnySequence::Borrowed(&[]),
            None,
            None,
        );
        env.declare("test", Value::Command(cmd.clone())).unwrap();

        // A real handshake first, then no forwarded input (marker byte 0),
        // then the command, then a tagged wire `JobControl{terminate}` frame
        // -- exactly what `do`'s own "sudo:relay" sends.
        let mut source = handshake_prefix();
        source.push(0u8);
        serialize_writer_sync(Value::Command(cmd), &mut source).unwrap();
        let terminate = model::PupFrame {
            body: Some(model::pup_frame::Body::JobControl(model::JobControl {
                action: Some(model::job_control::Action::Terminate(true)),
            })),
        };
        // Already a complete, self-delimited `PupFrame` -- must not also go
        // through `write_tagged`, which would wrap it a second time as
        // `PupFrame{data: ...}` and so never actually reach `on_job` as a
        // `JobControl` frame at all (see the analogous, more consequential
        // comment on `pup_to_returns_promptly_on_wire_terminate_with_an_open_forwarded_stream`
        // below, where this exact mistake -- caught while writing that test
        // -- silently made this one pass for the wrong reason, via the
        // clean-EOF-triggered `cancel_all` path rather than the wire-Terminate
        // one it's named for).
        source.extend_from_slice(&terminate.encode_length_delimited_to_vec());

        let (release_tx, release_rx) = crossbeam::channel::bounded::<()>(0);
        let source = BlockAfter {
            inner: Cursor::new(source),
            inner_exhausted: false,
            release: release_rx,
        };

        let out = SharedBuf::new();
        let (result_tx, result_rx) = crossbeam::channel::bounded(1);
        thread::spawn(move || {
            let _ = result_tx.send(pup_to(env, source, out, &state));
        });
        // Comfortably above what this should actually take (low milliseconds:
        // decoding one frame, cancelling one pump) and comfortably below "this
        // looks like it might just be a slow machine, not a real hang".
        let returned = result_rx.recv_timeout(Duration::from_secs(5)).is_ok();
        // Let the still-blocked connection (and whatever thread is waiting on
        // it) wind down before asserting.
        drop(release_tx);
        assert!(
            returned,
            "pup_to did not return within 5s after an explicit wire Terminate, with \
             the connection itself still open (no Eof to fall back on) -- a pump is \
             still blocked waiting for credit that will never come, orphaning the \
             process (see Finding A)"
        );
    }

    /// Reads everything from `first`, then (once, the first time `first` runs
    /// dry) sleeps `delay` before switching to `second` -- a real-world pause
    /// between two parts of one `Read`, folded into whichever single `read`
    /// call happens to straddle them, exactly like a real blocking socket
    /// pausing between two sends. Used below to guarantee the forwarded
    /// stream's own declaration has had time to be decoded (and its exchange
    /// registered with `ResponseContext`) well before the wire `Terminate`
    /// frame is even read, let alone acted on -- without this, both are
    /// sitting in one in-memory buffer from the start, and `spawn_detagging_pump`'s
    /// own thread (which races ahead of whatever is reading `piped`, since
    /// writing to `piped` -- an OS pipe with a real kernel buffer -- doesn't
    /// block on a reader for a payload this small) could reach and act on the
    /// `Terminate` before this process's own decode of `piped` has even
    /// started, let alone gotten far enough to register the exchange
    /// `request_finish_exchange` is supposed to act on.
    struct DelayedRead {
        first: Cursor<Vec<u8>>,
        delay: Option<Duration>,
        second: Cursor<Vec<u8>>,
        // Set once `second` has been read to its own end -- i.e. once the
        // pump thread reading this `Read` has gotten *past* whatever
        // happened for the frame(s) in `second` (here, the wire `Terminate`)
        // and reached the clean `Eof` right after. `pup_to` itself can
        // return promptly for reasons unrelated to this pump thread ever
        // making further progress (its own job-termination broadcast can
        // independently unblock a stuck consumer) -- so this is the signal
        // that actually distinguishes "the pump thread is fine" from "the
        // pump thread is deadlocked, forever, inside `on_job`", which
        // `pup_to`'s own return value alone can't.
        reached_eof: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }
    impl std::io::Read for DelayedRead {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.first.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            if let Some(delay) = self.delay.take() {
                std::thread::sleep(delay);
            }
            let n = self.second.read(buf)?;
            if n == 0 {
                self.reached_eof.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(n)
        }
    }

    /// Wraps `inner`, deferring its own clean `Eof` until `release` is
    /// signaled (sent to, or simply dropped) -- i.e. `inner` can run dry
    /// (return `Ok(0)`) without that `Eof` actually reaching whatever reads
    /// this `Read` until the test says so.
    ///
    /// This is what makes `pup_to_returns_promptly_on_wire_terminate_with_an_open_forwarded_stream`
    /// below actually lock the behavior that matters most: fix round 2's
    /// own version of this test (and the pre-existing Finding-A test) both
    /// still passed if `on_job`'s `cancel_all`/`request_finish_exchange`
    /// calls were removed outright (leaving only `apply_job_control`) --
    /// because both tests' sources hit a clean `Eof` right after the
    /// `Terminate` frame, and `spawn_detagging_pump`'s own `on_disconnect`
    /// (which runs unconditionally, on *any* pump exit, clean or not) papers
    /// over the gap by itself. That's not the shape of the real,
    /// cross-user `do` case this fix matters for: `do`'s own stdin stays
    /// open after sending `Terminate` (controlled by a process this one
    /// can't assume is even still listening, let alone about to disconnect)
    /// -- there is no `Eof` to fall back on at all. Blocking here, instead
    /// of letting `inner` run dry reach the pump immediately, reproduces
    /// exactly that: nothing closes this connection until the test itself
    /// decides to, well after whatever needed to happen already has.
    struct BlockAfter<R> {
        inner: R,
        inner_exhausted: bool,
        release: crossbeam::channel::Receiver<()>,
    }
    impl<R: std::io::Read> std::io::Read for BlockAfter<R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if !self.inner_exhausted {
                let n = self.inner.read(buf)?;
                if n > 0 {
                    return Ok(n);
                }
                self.inner_exhausted = true;
            }
            // Blocks until the test sends (or simply drops its sender) --
            // either way `recv()` returns, since a disconnect is itself a
            // valid "go ahead".
            let _ = self.release.recv();
            Ok(0)
        }
    }

    /// Bug 1 (fix round 2's own review), reproduced and fixed: `pup_inner`'s
    /// `on_job` closure runs on `spawn_detagging_pump`'s own thread -- the
    /// one thread that both feeds `piped` (the forwarded input's own source)
    /// and, before this fix, was made to call the *blocking*
    /// `ResponseContext::finish_exchange` on an explicit wire `Terminate`.
    /// That deadlocks: `finish_exchange`'s own `done.recv()` can't return
    /// until the forwarded-input exchange's `pup-stream-reader` thread
    /// reaches the end of `piped` -- which can't happen while the one thread
    /// that could ever write more to (or close) `piped` is itself blocked
    /// inside `finish_exchange`, waiting on exactly that.
    ///
    /// Reproduced here with a forwarded nested stream left genuinely open: a
    /// small, ordinarily well-formed stream is serialized to completion and
    /// then truncated well before its own `End` frame, simulating a peer
    /// that was cut off mid-stream -- declared, partially filled, never
    /// closed -- the same shape `drain_forwarded_input` above already knows
    /// how to consume (it loops on `stream.recv()` until that errors or
    /// ends). An explicit wire `JobControl{terminate}` (via `DelayedRead`,
    /// well after the stream's own declaration should have been decoded and
    /// registered) follows -- then, via `BlockAfter`, nothing: the
    /// connection itself stays open, deliberately not handing this process a
    /// clean `Eof` to fall back on, exactly like `do`'s own stdin after it
    /// sends `Terminate` to a peer this process can't assume is still
    /// listening. `pup_to` must still return promptly -- via
    /// `request_finish_exchange`'s non-blocking cancellation reaching the
    /// forwarded-input exchange's own dispatcher directly, see that
    /// method's own doc comment -- not depend on the connection ever
    /// closing, and not hang.
    #[test]
    fn pup_to_returns_promptly_on_wire_terminate_with_an_open_forwarded_stream() {
        let state = global_state();
        let env = Scope::create_root();

        let cmd: Command = <dyn CrushCommand>::command(
            drain_forwarded_input,
            true,
            true,
            AnySequence::Borrowed(&[AnyStr::Borrowed("global"), AnyStr::Borrowed("test")]),
            "test",
            "drains its own forwarded input",
            None::<&str>,
            Unknown,
            AnySequence::Borrowed(&[]),
            None,
            None,
        );
        env.declare("test", Value::Command(cmd.clone())).unwrap();

        // A small, ordinarily well-behaved forwarded stream -- serialized to
        // completion, `End` frame included -- then truncated at a real frame
        // boundary (found by decoding it the same way the real reader does,
        // not guessed by byte offset) to drop just that trailing `End`
        // frame: every row is still intact and decodes cleanly, but the
        // stream itself is left exactly as open as one whose peer was cut
        // off mid-stream, with nothing further ever arriving on it.
        let (output, input_stream) = streams(vec![ColumnType::new("value", ValueType::Integer, "")]).unwrap();
        thread::spawn(move || {
            for i in 0..5i128 {
                let _ = output.send(Row::new(vec![Value::from(i)]));
            }
        });
        let raw = SharedBuf::new();
        let forwarded = Value::Struct(crate::lang::data::r#struct::Struct::new(
            vec![("x", Value::TableInputStream(Arc::new(input_stream)))],
            None,
        ));
        serialize_writer(forwarded, raw.clone()).unwrap().join().unwrap();
        let raw_bytes = raw.take();
        let truncated = {
            let mut cursor = Cursor::new(raw_bytes.as_slice());
            // The leading `StreamHeader` + `SerializedValue` pair
            // (`write_value_frames`'s own output) that declares the struct
            // and its nested stream -- always kept whole.
            crate::lang::serialization::read_length_delimited::<model::StreamHeader>(&mut cursor, None)
                .unwrap()
                .expect("a StreamHeader frame");
            crate::lang::serialization::read_length_delimited::<model::SerializedValue>(&mut cursor, None)
                .unwrap()
                .expect("a SerializedValue frame");
            // Then every `StreamFrameRaw` frame after that (`run_value`'s own
            // framing for a nested stream) -- row frames, then a trailing
            // `End` -- recording each frame's own starting offset so the
            // very last one (the `End`) can be dropped by truncating right
            // before it, leaving every row frame before it untouched.
            let mut last_frame_start = cursor.position();
            loop {
                let start = cursor.position();
                match crate::lang::serialization::read_length_delimited::<model::StreamFrameRaw>(&mut cursor, None)
                    .unwrap()
                {
                    Some(_) => last_frame_start = start,
                    None => break,
                }
            }
            raw_bytes[..last_frame_start as usize].to_vec()
        };

        let mut first = handshake_prefix();
        first.push(1u8);
        serialize_writer_sync(Value::Command(cmd), &mut first).unwrap();
        write_tagged(&mut first, &truncated).unwrap();

        // A wire `JobControl{terminate}` frame is *already* a complete,
        // self-delimited `PupFrame` once `encode_length_delimited_to_vec`
        // encodes it -- unlike `truncated` above, this must not also go
        // through `write_tagged` (which would wrap it a second time, as
        // `PupFrame{data: <these already-complete bytes>}`, so the peer's
        // own `read_tagged_frame` would see a `Data` frame holding garbage
        // instead of ever seeing `JobControl` at all -- see `extra`'s own
        // handling in `run_mux`, which writes exactly these bytes verbatim
        // for the identical reason).
        let terminate = model::PupFrame {
            body: Some(model::pup_frame::Body::JobControl(model::JobControl {
                action: Some(model::job_control::Action::Terminate(true)),
            })),
        };
        let second = terminate.encode_length_delimited_to_vec();

        let reached_eof = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (release_tx, release_rx) = crossbeam::channel::bounded::<()>(0);
        let source = BlockAfter {
            inner: DelayedRead {
                first: Cursor::new(first),
                delay: Some(Duration::from_millis(500)),
                second: Cursor::new(second),
                reached_eof: reached_eof.clone(),
            },
            inner_exhausted: false,
            release: release_rx,
        };

        let out = SharedBuf::new();
        let (result_tx, result_rx) = crossbeam::channel::bounded(1);
        thread::spawn(move || {
            let _ = result_tx.send(pup_to(env, source, out, &state));
        });
        // The connection itself never closes (`BlockAfter` holds it open
        // until `release_tx` is used, below) -- so, unlike fix round 2's
        // own first version of this test, `pup_to` returning here cannot be
        // explained by a clean `Eof` ever reaching `spawn_detagging_pump`'s
        // `on_disconnect`: the *only* way the forwarded-input exchange's
        // "x" stream ever gets unblocked is `on_job`'s own
        // `request_finish_exchange` reaching the dispatcher directly and
        // failing it. This is the assertion that actually locks the
        // behavior this round's fix added, not the connection's own EOF
        // handling (already covered by `pup_to_releases_a_blocked_response_pump_on_wire_terminate`).
        let returned = result_rx.recv_timeout(Duration::from_secs(5)).is_ok();
        // Let the pump thread (and whatever else is still waiting on this
        // connection) wind down cleanly before asserting -- a panic further
        // down must not leave a thread blocked on `release_rx` forever.
        drop(release_tx);
        assert!(
            returned,
            "pup_to did not return within 5s after an explicit wire Terminate \
             with a forwarded stream left open and the connection itself still \
             open (no Eof to fall back on) -- on_job's own cancellation never \
             reached the forwarded-input exchange (see Bug 1, fix round 2)"
        );
        // Not the main assertion (see above) -- just confirms the pump
        // thread, now released, actually exits rather than leaking.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !reached_eof.load(std::sync::atomic::Ordering::SeqCst) {
            if std::time::Instant::now() > deadline {
                panic!("the detagging-pump thread never reached Eof even after being released");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
