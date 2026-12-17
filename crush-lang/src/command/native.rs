//! `NativeCommand`: the `CrushCommand` implementation for an external executable
//! discovered as a `.exec`/`.signature` pair (see
//! `docs/superpowers/plans/2026-11-22-native-commands-plan.md`). Argument binding is
//! shared with `Closure` via `bind_arguments` (`closure.rs`) rather than duplicated
//! here -- this module only adds what `Closure` doesn't need: packing the bound values
//! into a single `Value::Struct`, shipped across the wire to the child process as its
//! own argument frame.
//!
//! `eval` binds arguments (shared with `Closure`, see `bind_native_arguments` below),
//! spawns the `.exec` file via Task 9's TOCTOU-safe `verify_exec_file`/
//! `spawn_native_command`, and talks the wire protocol (Task 5's `write_native_request`/
//! `read_native_response`) over the child's stdin/stdout. Writing the request (and any
//! forwarded pipeline input) runs on its own thread, concurrently with reading the
//! response -- see the comments in `eval` itself for why: a child whose own input is
//! larger than the OS pipe buffer deadlocks otherwise. The response, once read, is
//! forwarded downstream *immediately* -- still potentially before the child itself has
//! exited, for a lazy stream value whose own background thread is still draining the
//! child's stdout -- rather than only once the child has exited: gating the forward on
//! the child's exit deadlocks for real on a streamed response larger than that lazy
//! value's own bounded internal channel (nothing downstream can start draining it
//! until it's actually received). `wait_with_control` below is the shared plumbing
//! both of `eval`'s waits (for the response, and separately, afterward, for the
//! child's actual exit) use to race crush's own job control (`StreamControlMessage`)
//! against whatever they're each actually waiting for -- see that function's own doc
//! comment for how it relates to (and deliberately differs from) `cmd.rs`'s own
//! `wait_for_child_inner`.
//!
//! Once the response is fully resolved -- immediately, for an atomic value; only once a
//! streamed value has been drained to its end, by whoever consumes it -- the child's
//! exit status is the backstop for any failure the command never explained itself: a
//! nonzero exit becomes a `ProcessExitedWithStatus`, a signal-killed one a
//! `ProcessKilledBySignal` (see `serialization::check_exit_status`), unless a
//! structured `Error` frame was already received, which always wins. See `eval`'s own comments for how
//! the streaming case defers this to the stream's completion step without racing it.

use crate::lang::any_str::AnyStr;
use crate::lang::argument::{Argument, ArgumentDefinition, ArgumentValue, ValidationArgument};
use crate::lang::ast::source::Source;
use crate::lang::command::closure::{PositionalBinding, bind_arguments};
use crate::lang::command::native_exec::{spawn_native_command, verify_exec_file};
use crate::lang::command::{CrushCommand, NativeSignature, OutputType, Parameter, PipeInputType};
use crate::lang::data::r#struct::Struct;
use crate::lang::errors::{
    CrushError, CrushResult, argument_error, error, serialization_error, terminate,
};
use crate::lang::help::Help;
use crate::lang::helper::HelperSpec;
use crate::lang::helper::client::{COMPLETE_TIMEOUT, HelperOutcome, OUTPUT_TIMEOUT};
use crate::lang::helper::pool::{HelperAccess, HelperPool, session_pool};
use crate::lang::helper::protocol::{
    self, Candidate, HelperRequest, HelperRequestKind, OutputAnswer, complete_answer, helper_argument,
    helper_receiver, output_answer,
};
use crate::lang::job_control::{ChannelBasedController, StreamControlMessage};
use crate::lang::serialization::SerializationState;
use crate::lang::serialization::model::Element;
use crate::lang::serialization::{
    ExitStatusCheck, ResponseContext, apply_exit_status_backstop, check_exit_status,
    negotiate_as_initiator, read_native_response, serialize_writer, write_native_request,
};
use crate::lang::state::contexts::{CommandContext, EvalContext};
use crate::lang::state::global_state::GlobalState;
use crate::lang::state::scope::{Scope, ScopeType};
use crate::lang::value::{Value, ValueType};
use crossbeam::channel::{Receiver, bounded, select};
use nix::sys::signal;
use nix::unistd::Pid;
use std::fmt::{Display, Formatter};
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::Arc;

/// Binds `arguments` against `signature_data` the way a closure call would (via
/// `bind_arguments`, shared with `Closure`) -- except that unnamed arguments fill every
/// parameter not given by name in order, defaulted or not, the way a builtin's
/// `#[signature]` binds them (`PositionalBinding::InOrder`) -- inside a fresh, throwaway child scope of
/// `parent_scope` -- then reads every one of `signature_data`'s own parameter names back
/// out of that scope and assembles them into a single `Value::Struct`.
///
/// No `CommandContext`/`JobHandle` is needed for this: a plain child scope (`ScopeType::
/// Block`) is enough, since nothing reads the scope back afterward the way `Closure::
/// eval_inner` does (for stack traces) -- there's no need for `ScopeType::Command`
/// bookkeeping here.
///
/// The returned struct deliberately has **no class** (`Struct::new(..., None)`): a
/// security fix elsewhere in this codebase (restricted deserialization, see
/// `check_restricted_arguments`) closed a real bug where a struct's own parent (now
/// class) link could smuggle data past a restricted-deserialization allowlist, and that
/// fix's safety assumption -- that a value built by this trusted argument-binding path
/// never has a class -- depends on this staying `None` forever. Never add one later, however
/// natural that might seem; it would silently reopen that hole.
pub fn bind_native_arguments(
    signature_data: &[Parameter],
    name: &AnyStr,
    source: &Source,
    arguments: Vec<Argument>,
    parent_scope: &Scope,
    global_state: &GlobalState,
) -> CrushResult<Value> {
    let child_scope = parent_scope.create_child(parent_scope, ScopeType::Block);
    let mut eval_context = EvalContext::new(child_scope, global_state.clone(), None);
    bind_arguments(
        signature_data,
        name,
        source,
        arguments,
        &mut eval_context,
        PositionalBinding::InOrder,
    )?;

    let mut fields = Vec::with_capacity(signature_data.len());
    for param in signature_data {
        match eval_context.env.get(&param.name)? {
            Some(value) => {
                check_allowed(param, &value, source)?;
                fields.push((param.name.clone(), value))
            }
            None => {
                return error(format!(
                    "`{}`: Internal error: parameter `{}` was not bound.",
                    name, param.name
                ));
            }
        }
    }

    Ok(Value::Struct(Struct::new(fields, None)))
}

/// Enforces a parameter's `allowed` list on its bound value, the way a builtin's
/// `#[signature]`-generated parser does, with the same message. The default is never
/// rejected, whether or not it is in the list.
fn check_allowed(param: &Parameter, value: &Value, source: &Source) -> CrushResult<()> {
    let Some(allowed) = &param.allowed else {
        return Ok(());
    };
    if allowed.contains(value) || param.default.as_ref() == Some(value) {
        return Ok(());
    }
    argument_error(
        format!("Only the following values are allowed: {}", allowed_text(allowed)),
        source,
    )
}

/// Renders an `allowed` list the way the `#[signature]` macro's `{:?}` of its Rust array
/// does: strings quoted, everything else as displayed, e.g. `["A", "AAAA"]` or `[1, 2]`.
fn allowed_text(allowed: &[Value]) -> String {
    let items = allowed
        .iter()
        .map(|v| match v {
            Value::String(s) => format!("{:?}", s.to_string()),
            other => other.to_string(),
        })
        .collect::<Vec<_>>();
    format!("[{}]", items.join(", "))
}

/// True exactly for a `std::io::ErrorKind::BrokenPipe` wrapped as a plain
/// `CrushErrorType::IOError` -- the shape a write to the child's stdin takes once the
/// child itself has exited after getting its own `EPIPE` (see the input-writer
/// thread's join below, in `eval`). Deliberately narrow: any *other* I/O error kind
/// (permission denied, disk full, ...) must still propagate as a real failure, so
/// this is checked with a `matches!` against the specific variant/kind rather than
/// just "did the writer thread return any `Err` at all". Thin wrapper around
/// `CrushError::is_broken_pipe`, the shared check every call site that needs this
/// same benign-broken-pipe treatment uses (see e.g. `native-procs/src/main.rs`'s own
/// response-writing side of this exact pipe).
fn is_benign_broken_pipe(err: &CrushError) -> bool {
    err.is_broken_pipe()
}

/// Races `done` (any channel reporting the real, final outcome of whatever this call
/// is actually waiting for -- either the child's own exit, via `spawn_native_command`'s
/// dedicated wait thread, or a native command response becoming available, via the
/// dedicated response-reading thread `eval` spawns below) against `control` (the
/// `StreamControlMessage` channel `NativeCommand::eval` registers against this
/// command's own job), mapping `Pause`/`Resume`/`Terminate` onto
/// `SIGSTOP`/`SIGCONT`/`SIGKILL` sent directly to `pid` -- mirroring `cmd.rs`'s own
/// `wait_for_child_inner` in *shape* (a recursive `select!` between the same two kinds
/// of channel), but not reusing it: that function also hands the real controlling
/// terminal to its child and back (`tcsetpgrp`, its own `Stopped` event tracking tied
/// to that handoff), none of which applies here -- a native command only ever talks
/// the wire protocol over ordinary pipes, never the real terminal. There is also no
/// `Stopped` event to react to: the dedicated wait thread calls plain `Child::wait()`
/// (not a `WUNTRACED` `waitpid`, unlike `cmd.rs`'s own waiter), which blocks straight
/// through a `SIGSTOP` this function itself might send and only ever reports a true,
/// final exit.
///
/// Generic over `T` (and over `done`'s own element type, `CrushResult<T>`) precisely
/// so `eval` below can reuse this one function for both of its two genuinely
/// independent waits -- waiting for the child's response (`T = CrushResult<Value>`:
/// the inner result is reading the response's own outcome, kept apart from this
/// function's own job-control errors) and waiting for the child's actual exit
/// (`T = ExitStatus`, for the exit-status backstop) -- each racing the *same* `control` channel
/// against a different "done" signal, rather than duplicating this whole
/// Pause/Resume/Terminate dance a second time. See `eval`'s own comment for why those
/// two waits are kept separate (and in that order) rather than combined into one
/// three-way race.
fn wait_with_control<T>(
    pid: Pid,
    done: &Receiver<CrushResult<T>>,
    control: &Receiver<StreamControlMessage>,
) -> CrushResult<T> {
    select! {
        recv(done) -> res => match res {
            Ok(r) => r,
            Err(err) => Err(err.into()),
        },
        recv(control) -> message => match message {
            Ok(StreamControlMessage::Terminate) => {
                let _ = signal::kill(pid, signal::Signal::SIGKILL);
                terminate()
            }
            Ok(StreamControlMessage::Resume) | Ok(StreamControlMessage::ResumeForeground) => {
                wait_with_control(pid, done, control)
            }
            Ok(StreamControlMessage::Pause) => {
                let _ = signal::kill(pid, signal::Signal::SIGSTOP);
                loop {
                    match control.recv() {
                        Ok(StreamControlMessage::Resume) | Ok(StreamControlMessage::ResumeForeground) => {
                            let _ = signal::kill(pid, signal::Signal::SIGCONT);
                            break;
                        }
                        Ok(StreamControlMessage::Terminate) => {
                            let _ = signal::kill(pid, signal::Signal::SIGKILL);
                            return terminate();
                        }
                        Ok(StreamControlMessage::Pause) => {}
                        Err(err) => return Err(err.into()),
                    }
                }
                wait_with_control(pid, done, control)
            }
            Err(err) => Err(err.into()),
        },
    }
}

/// `eval`'s own wait for the child's real exit, once its response has already been
/// forwarded downstream -- purely job-control bookkeeping at this point (so
/// `terminate`/`pause`/`resume` keep working against a child that may still be
/// writing more stream frames), never a precondition for anything downstream seeing
/// the result. A thin wrapper around `wait_with_control` so call sites read the same
/// way they did before that function was generalized.
fn wait_for_native_child(
    pid: Pid,
    exit: &Receiver<CrushResult<ExitStatus>>,
    control: &Receiver<StreamControlMessage>,
) -> CrushResult<ExitStatus> {
    wait_with_control(pid, exit, control)
}

/// How long `eval` waits, after a failed handshake, for the child to exit on its own
/// before giving up on its exit status and killing it -- see
/// `wait_for_native_child_bounded`. Generous for a child that has already exited or
/// is about to (its stdin/stdout are closed by then, so one blocked on either pipe
/// fails out at once), and short enough not to stall on one that never will.
const HANDSHAKE_FAILURE_EXIT_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Like `wait_for_native_child`, but gives up after `timeout`, returning `Ok(None)`
/// if the child still hasn't exited by then. Only a `Terminate` is acted on while
/// waiting (killing the child, exactly like `wait_with_control`); a `Pause`/`Resume`
/// arriving in that short window is simply dropped, since the caller is on its way
/// to failing (and killing the child) either way.
fn wait_for_native_child_bounded(
    pid: Pid,
    exit: &Receiver<CrushResult<ExitStatus>>,
    control: &Receiver<StreamControlMessage>,
    timeout: std::time::Duration,
) -> CrushResult<Option<ExitStatus>> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        select! {
            recv(exit) -> res => return match res {
                Ok(status) => status.map(Some),
                Err(err) => Err(err.into()),
            },
            recv(control) -> message => match message {
                Ok(StreamControlMessage::Terminate) => {
                    let _ = signal::kill(pid, signal::Signal::SIGKILL);
                    return terminate();
                }
                Ok(_) => {}
                Err(err) => return Err(err.into()),
            },
            default(remaining) => return Ok(None),
        }
    }
}

/// A `CrushCommand` backed by an external executable, found as a `.exec`/`.signature`
/// pair. Its metadata (`signature_data`/`signature_string`/`short_help`/`long_help`/
/// `output`) all come straight from the parsed `.signature` file (`NativeSignature`);
/// `exec_path` is the `.exec` file itself, passed to `verify_exec_file` on every
/// `eval` -- re-verified fresh each call rather than cached from discovery time, so a
/// `.exec` file replaced after discovery (or one that's since become setuid-unsafe)
/// is never trusted on the strength of a stale, earlier check.
pub struct NativeCommand {
    name: AnyStr,
    signature_data: Vec<Parameter>,
    signature_string: String,
    short_help: String,
    long_help: String,
    output: OutputType,
    exec_path: PathBuf,
    helper: Option<HelperSpec>,
}

impl NativeCommand {
    /// `path` is the dotted namespace path this command is actually reachable
    /// under (e.g. `["io"]` for `$io.ping`), known by the caller from the
    /// directory structure discovery walked to find this command's own
    /// `.exec`/`.signature` pair -- there's no compile-time equivalent of a
    /// builtin's own `#[signature(module.command_name, ...)]` to bake this in
    /// ahead of time, so it's threaded in here instead, the one place this
    /// command's own displayed signature gets built. Mirrors
    /// `signature::generate_signature`'s own `$<path>.<name>` convention
    /// exactly (empty `path` means a root-level command, shown bare with no
    /// `$` prefix at all, same as that function's own `path.is_empty()` case).
    pub fn native_command(
        name: AnyStr,
        signature: NativeSignature,
        exec_path: PathBuf,
        path: Vec<String>,
        helper: Option<HelperSpec>,
    ) -> NativeCommand {
        let full_name = if path.is_empty() {
            name.to_string()
        } else {
            format!("${}.{}", path.join("."), name)
        };
        let signature_string = format!(
            "{} {}",
            full_name,
            signature
                .parameters
                .iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(" "),
        );
        // Joined with a single newline, not a blank line, matching the convention a
        // builtin's own `#[signature(..., long = "...")]` repeated-attribute long help
        // already uses (`metadata.long_description.join("\n")` in `signature/src/lib.
        // rs`): each array entry here is one word-wrapped *line* of a single flowing
        // paragraph (see the design spec's own worked example, where four consecutive
        // entries form one sentence spanning "and" -> "reports..."), not four separate
        // paragraphs -- an explicit blank `""` entry is how a `.signature` file would
        // ask for an actual paragraph break, exactly like a builtin's own `long = ""`.
        // Joining with `"\n\n"` here previously rendered every wrapped line as its own
        // paragraph.
        let mut long_help = signature.long_help.join("\n");
        // Examples are rendered exactly as `#[signature(..., example = "...")]`
        // renders a builtin's (`signature/src/lib.rs`): after the description and a
        // blank line, a "# Examples" heading, a blank line, then one line per
        // example, indented four spaces so it renders as a code block.
        if !signature.examples.is_empty() {
            if !long_help.is_empty() {
                long_help.push_str("\n\n");
            }
            long_help.push_str("# Examples\n");
            for example in &signature.examples {
                long_help.push_str("\n    ");
                long_help.push_str(example);
            }
        }
        NativeCommand {
            name,
            signature_data: signature.parameters,
            signature_string,
            short_help: signature.short_help,
            long_help,
            output: signature.output,
            exec_path,
            helper,
        }
    }

    /// The validated helper declared by this command's signature, if any.
    pub fn helper(&self) -> Option<&HelperSpec> {
        self.helper.as_ref()
    }
}

impl Display for NativeCommand {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name)
    }
}

impl Help for NativeCommand {
    fn signature(&self) -> String {
        self.signature_string.clone()
    }

    fn short_help(&self) -> String {
        self.short_help.clone()
    }

    fn long_help(&self) -> Option<String> {
        // Mirrors `SimpleCommand::long_help`'s own combining of its description
        // with its own "## Input signature"/"## Output signature" sections --
        // both built the same shared way now, from a real `Parameter` list,
        // whether that list came from a macro-generated `completion_data` or,
        // here, straight from this native command's own parsed `.signature`.
        super::join_help_sections([
            (!self.long_help.is_empty()).then(|| self.long_help.clone()),
            super::input_signature_section(&self.signature_data),
            self.output.format(),
        ])
    }
}

impl CrushCommand for NativeCommand {
    fn eval(&self, mut context: CommandContext) -> CrushResult<()> {
        // Taken via `remove_arguments` (leaves `context.arguments` an empty `Vec`
        // rather than actually moving the field out) specifically so `context` as a
        // whole stays usable afterward -- `spawn_native_command` below needs `&context`,
        // which a genuine partial move of one of its fields would make impossible to
        // take.
        let has_input = context.input.is_pipeline();
        let raw_arguments = context.remove_arguments();
        let arguments = bind_native_arguments(
            &self.signature_data,
            &self.name,
            &context.source,
            raw_arguments,
            &context.scope,
            &context.global_state,
        )?;

        let verified = verify_exec_file(&self.exec_path)?;
        let (pid, stdin, stdout, exit_receiver) = spawn_native_command(verified, &context)?;
        let pid = Pid::from_raw(pid as i32);

        // Registered *before* the handshake below starts -- not after -- so a child
        // that never speaks the handshake at all (e.g. a genuinely hung or malicious
        // command, or the `sleep` native-test-fixture scenario `tests/
        // native_command_terminate_kills_child.crush` exists specifically to exercise)
        // can still be `terminate`d through the normal job-control mechanism, rather
        // than being unreachable until this function would otherwise have gotten
        // around to checking for it. This is also why the handshake itself is run on
        // its own thread below (`wait_with_control`-raced against this same
        // `control_receiver`, exactly like the response-read/exit waits further down)
        // rather than as a plain blocking call on this thread: a plain call has no way
        // for a `Terminate` arriving mid-handshake to ever interrupt it.
        let (control_sender, control_receiver) = bounded(1);
        context
            .next_command_handle()
            .register(Arc::from(ChannelBasedController::new(control_sender)));

        // Negotiated first -- before either of the write/read threads below is ever
        // spawned: the handshake is a few bytes each way, nothing like the real
        // request/response payloads the big comment above explains are split onto
        // their own threads specifically to avoid a two-pipe deadlock, so doing it
        // here first doesn't reintroduce that risk. Matches `do`'s own negotiation in
        // `builtins/users.rs` (Task 4) and `$remote.exec`'s in `builtins/remote.rs`
        // (Task 5), except run on its own thread (see the comment above) so it can be
        // raced against `control_receiver` the same way `response_receiver`/
        // `exit_receiver` are below -- `stdin`/`stdout` are sent back out through the
        // channel once negotiation succeeds, so the write/read threads below still get
        // to use the very same handles. A `terminate` during the handshake (including
        // one stopping a child that never speaks it at all) kills `pid` via
        // `wait_with_control`'s own `Terminate` arm; a failed handshake goes through
        // the structured-error/exit-status-backstop policy (see the match below)
        // before the child is killed, if it hasn't exited by then.
        // `spawn_native_command`'s own "native-command:wait" thread (already running)
        // reaps it from here, same as it would for any other exit path through this
        // function.
        //
        // Everything the response reader needs to turn a `Log` frame into a real
        // `Warning` -- attributed to this command's own name and this invocation's own
        // call site, the same two things `bind_native_arguments` above reports
        // argument errors against -- plus the shared flag recording whether a
        // structured `Error` frame arrived anywhere in the response (see
        // `ResponseContext::saw_structured_error` for when reading it is race-free).
        // Created before the handshake, since the handshake itself can already
        // receive such a frame: a child that fails before it can negotiate at all
        // (native-procs'/native-threads'/native-ping's own hardening failure, which
        // must happen before anything reads stdin) writes its structured error
        // response where the handshake reply belongs -- see `read_protocol_selected`.
        let response_context = ResponseContext::new(
            context.global_state.clone(),
            Some(self.name.to_string()),
            Some(context.source.clone()),
        );
        let (negotiate_sender, negotiate_receiver) = bounded(1);
        let negotiate_context = response_context.clone();
        std::thread::Builder::new()
            .name("native-command:negotiate".to_string())
            .spawn(move || {
                let mut stdin = stdin;
                let mut stdout = stdout;
                // Wrapped in an outer `Ok`, like the response reader below, so a
                // failed handshake stays distinguishable from `wait_with_control`'s
                // own errors (a `terminate`, a disconnect).
                let result = match negotiate_as_initiator(&mut stdin, &mut stdout, Some(&negotiate_context)) {
                    Ok(_version) => Ok((stdin, stdout)),
                    Err(err) => {
                        // Closed before reporting, so a child still alive and blocked
                        // on either pipe sees EOF/EPIPE and exits, giving the
                        // exit-status backstop below something to judge promptly.
                        drop(stdin);
                        drop(stdout);
                        Err(err)
                    }
                };
                let _ = negotiate_sender.send(Ok(result));
            })?;
        let (mut stdin, stdout) = match wait_with_control(pid, &negotiate_receiver, &control_receiver) {
            Ok(Ok(pair)) => pair,
            // The handshake itself failed. A structured error the child sent in its
            // place wins outright, exactly as in the response phase below. Anything
            // else (no reply at all, garbage) is only a symptom: a child that crashed
            // or exited before negotiating -- its exit status is the real story, so
            // the exit-status backstop gets its say here too, rather than this
            // returning before it ever could. Its wait is bounded, though: unlike in
            // the response phase, the child may also be alive and simply not speaking
            // the handshake, and that must not hang this call.
            Ok(Err(err)) => {
                let mut exited = false;
                let result = apply_exit_status_backstop(Err(err), &response_context, || {
                    match wait_for_native_child_bounded(
                        pid,
                        &exit_receiver,
                        &control_receiver,
                        HANDSHAKE_FAILURE_EXIT_GRACE,
                    )? {
                        Some(status) => {
                            exited = true;
                            check_exit_status(&self.name, status)
                        }
                        None => Ok(()),
                    }
                });
                if !exited {
                    let _ = signal::kill(pid, signal::Signal::SIGKILL);
                }
                return result;
            }
            Err(err) => {
                let _ = signal::kill(pid, signal::Signal::SIGKILL);
                return Err(err);
            }
        };

        // Fetched up front -- an ordinary, already-materialized channel receive, not
        // something that itself needs to run concurrently with anything below.
        let input_value = if has_input {
            Some(context.input.recv()?)
        } else {
            None
        };

        // Writing the request (and any forwarded input) and reading the response are
        // each run on their own thread, concurrently with each other and with
        // whatever this function's own thread does below -- never one gated
        // sequentially behind another. Writing everything first and only then
        // blocking on the child's exit before ever reading its response (the
        // original structure) deadlocks for real whenever either direction's payload
        // is larger than the OS pipe buffer and the child doesn't fully drain/produce
        // until the other side has also started moving (a classic two-pipe deadlock)
        // -- confirmed to actually hang with a realistic ~200KB argument value, see
        // `tests/native_command_large_payload_round_trip.crush`.
        let write_handle = std::thread::Builder::new()
            .name("native-command:write-input".to_string())
            .spawn(move || -> CrushResult<()> {
                write_native_request(arguments, has_input, &mut stdin)?;
                match input_value {
                    Some(v) => serialize_writer(v, stdin)?.join(),
                    None => {
                        // Closes the pipe (EOF) immediately, rather than waiting for
                        // `stdin` to merely go out of scope once this closure
                        // returns, which could otherwise leave the child waiting on
                        // more input that will never come for however long reading
                        // the response takes.
                        drop(stdin);
                        Ok(())
                    }
                }
            })?;

        // The exit-status backstop for a *streamed* response, which can't be run
        // here in `eval`: the stream is only fully drained (and any mid-stream
        // `Error` frame only seen) by whoever consumes it downstream, possibly long
        // after this function has returned. So it's handed to the stream itself
        // instead, run by `read_table_stream`/`read_binary_stream`'s completion step
        // after their reader thread is joined -- and only when that thread saw no
        // structured error. It learns the child's exit status from this function,
        // below, once `wait_for_native_child` has it: blocking for that at the end of
        // the stream never deadlocks, since by then the reader thread has already
        // stopped reading the child's stdout, so nothing the child is still doing
        // waits on the consumer. If this function returns without ever sending a
        // status (an error, a `terminate`), `exit_status_sender` is dropped and the
        // check sees a disconnect instead: no status to judge, no override.
        let (exit_status_sender, exit_status_receiver) = bounded::<ExitStatus>(1);
        let backstop_name = self.name.clone();
        let stream_exit_check: ExitStatusCheck = Box::new(move || match exit_status_receiver.recv() {
            Ok(status) => check_exit_status(&backstop_name, status),
            Err(_) => Ok(()),
        });

        // Reported through a channel (not just the thread's own `JoinHandle`)
        // specifically so it can be raced against `control_receiver` below via
        // `wait_with_control`, exactly like `exit_receiver` already is -- a child
        // that never produces a response at all (e.g. hangs reading its own stdin)
        // must still be `terminate`-able while this is waiting on it, not just once
        // `wait_for_native_child` below gets a turn. The response itself is wrapped
        // in an outer `Ok` so a failure *reading the response* stays distinguishable
        // from one of `wait_with_control`'s own (a `terminate`, a disconnect): only
        // the former goes on to consult the child's exit status below.
        let (response_sender, response_receiver) = bounded(1);
        let response_scope = context.scope.clone();
        let reader_context = response_context.clone();
        std::thread::Builder::new()
            .name("native-command:read-response".to_string())
            .spawn(move || {
                // Dropping the sender without a send (a panic unwinding through this
                // closure) disconnects the channel, which `wait_with_control` already
                // turns into an ordinary `CrushResult::Err` via `Receiver::recv`'s own
                // `RecvError` -- no separate panic-detecting `join()` needed here, the
                // way the old structure had for this exact thread.
                let _ = response_sender.send(Ok(read_native_response(
                    stdout,
                    &response_scope,
                    &reader_context,
                    Some(stream_exit_check),
                )));
            })?;

        // Waits for the response to become available -- racing `control_receiver` the
        // whole time, so a `Terminate` arriving before the child has produced anything
        // still kills it promptly -- then forwards it downstream *immediately*,
        // deliberately *before* waiting for the child to actually exit below. The
        // previous structure gated this forward on `wait_for_native_child` returning
        // first, which deadlocks for real on a streamed (lazy `TableInputStream`/
        // `BinaryInputStream`) response larger than its own bounded internal channel:
        // `read_native_response` returns such a value as soon as its *header* frame is
        // read, having already started a background thread draining the child's
        // stdout into that bounded channel -- but nothing downstream can start pulling
        // rows back out of it until this function actually hands the value to
        // `context.output`. Gate that on the child's exit instead, and once the
        // channel fills, the draining thread blocks, the pipe backs up, the child
        // blocks writing more, and the child never exits -- see
        // `tests/native_command_large_stream_round_trip.crush` for the confirmed
        // repro. Sending as soon as the response itself is ready (which, for exactly
        // this kind of lazy value, is well before the child need have exited at all)
        // lets whatever's downstream start draining concurrently with everything
        // below.
        let value = match wait_with_control(pid, &response_receiver, &control_receiver)? {
            Ok(value) => value,
            // A structured error is the command's own explanation, and wins outright
            // -- the exit status is irrelevant (`apply_exit_status_backstop` never
            // waits for it). The flag is final here: its only writer for this
            // (top-level) part of the response is the reader thread above, which set
            // it before sending the result just received. Anything else (no response
            // at all, a truncated or corrupt one) is only a symptom: if the child also
            // exited abnormally, that's the real story. Reading the response has
            // already finished (and dropped the child's stdout), so the child can't
            // be blocked on us any more.
            Err(err) => {
                return apply_exit_status_backstop(Err(err), &response_context, || {
                    let status = wait_for_native_child(pid, &exit_receiver, &control_receiver)?;
                    check_exit_status(&self.name, status)
                });
            }
        };
        let is_stream = matches!(value, Value::TableInputStream(_) | Value::BinaryInputStream(_));
        context.output.send(value)?;

        // Only now wait for the child to actually exit -- purely job-control
        // bookkeeping as far as anything downstream is concerned (`terminate`/
        // `pause`/`resume` still need to reach a child that may still be alive, e.g.
        // still writing more frames of the stream value already forwarded above),
        // never a precondition for anything downstream seeing the result.
        let status = wait_for_native_child(pid, &exit_receiver, &control_receiver)?;
        if is_stream {
            // The stream's own completion step runs the check (see
            // `stream_exit_check` above); checking here instead would race the reader
            // thread that may yet see a structured `Error` frame. Fails harmlessly if
            // the stream was already dropped undrained (nothing left to check for).
            //
            // Checked (during the pup pull-based flow control plan's own final
            // review) that this is genuinely unaffected by that plan's
            // discovery of the equivalent hook going dead in `do`/`$remote.exec`
            // (see `apply_exit_status_backstop`'s callers in `users.rs`/
            // `remote.rs`): that happened because their long-lived write path
            // (`begin_long_lived_write`) always serializes its response as
            // `StreamHeader::Value`, which `read_response_value` routes to the
            // atomic branch, never the `Table`/`Binary` one whose completion
            // step actually wires this hook. Native commands are untouched by
            // that plan -- their wire protocol still produces a genuine
            // `StreamHeader::Table`/`Binary` for a streamed response (see
            // `read_response_value`/`read_table_stream`/`read_binary_stream`),
            // so `stream_exit_check` really does run, via `with_producer`/
            // `set_producer`, when the stream reaches its own end.
            let _ = exit_status_sender.send(status);
        } else {
            // An atomic response is already fully resolved -- any structured error
            // would have returned above -- so the check runs right here. Its error
            // overrides the value already sent downstream: a nonzero exit means
            // something went wrong even if a value was delivered first.
            apply_exit_status_backstop(Ok(()), &response_context, || {
                check_exit_status(&self.name, status)
            })?;
        }

        match write_handle
            .join()
            .map_err(|_| CrushError::from("native command input writer thread panicked".to_string()))?
        {
            Ok(()) => {}
            Err(err) if is_benign_broken_pipe(&err) => {
                // The child stopped reading its own stdin -- not because
                // something is actually wrong, but because *its own* stdout
                // was already closed by a downstream consumer that stopped
                // consuming early (the canonical, entirely normal pipeline
                // case: `seq 200000 | $net.ping "x" | head 5`). Once `head`
                // closes its end, the child gets `EPIPE` writing its own
                // response and exits -- and once it's gone, it's no longer
                // reading its stdin either, so this thread's own write to it
                // gets `EPIPE` right back. The response this call already
                // forwarded downstream (see the `context.output.send(value)`
                // call above) is unaffected and already correct; failing the
                // whole script over the input side's own, now-moot write is
                // exactly the surprising, non-local failure `cmd.rs` already
                // treats as benign for the equivalent situation (a child
                // that's stopped reading because it's done, reported via
                // `global_state.warn` rather than propagated as a hard
                // error). Any *other* I/O error kind (a real disk-full,
                // permission error, etc.) still propagates normally below --
                // only this specific, expected shape is swallowed.
                context.global_state.warn(&err);
            }
            Err(err) => return Err(err),
        }

        Ok(())
    }

    fn might_block(&self, _arguments: &[ArgumentDefinition]) -> bool {
        true
    }

    fn name(&self) -> AnyStr {
        self.name.clone()
    }

    fn serialize(
        &self,
        _elements: &mut Vec<Element>,
        _state: &mut SerializationState,
    ) -> CrushResult<usize> {
        serialization_error("A native command cannot be serialized")
    }

    fn output_type(&self, input: &OutputType) -> Option<ValueType> {
        self.output.calculate(input).cloned()
    }

    fn completion_data(&self) -> &[Parameter] {
        &self.signature_data
    }

    fn definition(&self) -> Option<String> {
        None
    }

    fn kind(&self) -> &'static str {
        "native"
    }

    fn has_dynamic_output(&self) -> bool {
        self.helper.as_ref().is_some_and(|h| h.dynamic_output)
    }

    /// Asks this command's helper, if its signature declares `dynamic_output`. Anything
    /// short of an answer -- no helper allowed or running, a timeout, a dead helper, an
    /// `$empty` or malformed answer, or for highlighting no reply yet -- gives the
    /// static output. Only an error reply is passed on as an error.
    fn dynamic_output_with(
        &self,
        access: &HelperAccess,
        receiver: Option<ArgumentValue>,
        pipe_input: PipeInputType,
        arguments: &[ValidationArgument],
    ) -> Option<CrushResult<OutputType>> {
        let helper = self.helper.as_ref().filter(|h| h.dynamic_output)?;
        let fallback = Some(Ok(self.output.clone()));
        let Some(client) = access.client(&helper.path) else {
            return fallback;
        };
        let request = HelperRequest {
            id: 0,
            command: self.name.to_string(),
            arguments: arguments.iter().map(helper_argument).collect(),
            kind: HelperRequestKind::Output {
                input: protocol::pipe_input(&pipe_input),
                receiver: receiver.as_ref().map(helper_receiver),
            },
        };
        let reply = match access {
            HelperAccess::Highlight => {
                // A request that can't be serialized would kill the helper if sent.
                if request.key().is_none() {
                    return fallback;
                }
                match session_pool().and_then(|p| p.highlight_lookup(&helper.path, &request)) {
                    Some(reply) => reply,
                    None => return fallback,
                }
            }
            _ => match client
                .send(&request.command, request.arguments, request.kind)
                .wait(OUTPUT_TIMEOUT)
            {
                HelperOutcome::Reply(reply) => reply,
                HelperOutcome::TimedOut | HelperOutcome::Failed => return fallback,
            },
        };
        match reply {
            Ok(value) => match output_answer(value) {
                Ok(OutputAnswer::Type(t)) => Some(Ok(OutputType::Known(t))),
                Ok(OutputAnswer::Fallback) | Err(_) => fallback,
            },
            Err(e) => Some(Err(e)),
        }
    }

    /// Asks this command's helper, if its signature declares `custom_completion` and
    /// this is an interactive session (the only place helpers are started for
    /// completion). Anything short of a list of candidates -- no helper running yet
    /// (one is then started in the background), a timeout, a dead helper, an error
    /// reply, an `$empty` or malformed answer -- is `None`.
    fn custom_completions(
        &self,
        parameter: Option<&str>,
        prefix: &str,
        arguments: &[ValidationArgument],
    ) -> Option<Vec<Candidate>> {
        self.custom_completions_in(session_pool(), parameter, prefix, arguments)
    }
}

impl NativeCommand {
    /// `custom_completions`, with the pool to get the helper from passed in.
    fn custom_completions_in(
        &self,
        pool: Option<&HelperPool>,
        parameter: Option<&str>,
        prefix: &str,
        arguments: &[ValidationArgument],
    ) -> Option<Vec<Candidate>> {
        let helper = self.helper.as_ref().filter(|h| h.custom_completion)?;
        // Never waits for a helper to start (that can take up to `START_TIMEOUT`):
        // with none running, one is started in the background and this Tab gets the
        // static completion.
        let pool = pool?;
        let client = match pool.running(&helper.path) {
            Some(client) => client,
            None => {
                pool.start_in_background(&helper.path);
                return None;
            }
        };
        let reply = client.send(
            &self.name,
            arguments.iter().map(helper_argument).collect(),
            HelperRequestKind::Complete {
                parameter: parameter.map(|p| p.to_string()),
                prefix: prefix.to_string(),
            },
        );
        match reply.wait(COMPLETE_TIMEOUT) {
            HelperOutcome::Reply(Ok(value)) => complete_answer(value).ok().flatten(),
            HelperOutcome::Reply(Err(_)) | HelperOutcome::TimedOut | HelperOutcome::Failed => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::ast::source::SourceType;
    use crate::lang::command::parse_signature;
    use crate::lang::state::global_state::{GlobalState, RunMode};
    use crate::lang::state::scope::Scope;

    fn test_global_state() -> GlobalState {
        let (printer, _handle) = crate::lang::printer::noop();
        GlobalState::new(printer, RunMode::NonInteractive, Scope::create_root()).unwrap()
    }

    #[test]
    fn binding_produces_a_struct_with_the_bound_fields() {
        let root = Scope::create_root();
        let global_state = test_global_state();
        let sig = parse_signature(
            r#"{"short_help": "t", "parameters": [
            {"name": "x", "type": "integer"},
            {"name": "y", "type": "string", "default": "hi"}
        ]}"#,
        )
        .unwrap();
        let source = Source::new(SourceType::Input, Arc::from(""));
        let args = vec![Argument::unnamed(Value::from(5i128), &source)];
        let result = bind_native_arguments(
            &sig.parameters,
            &AnyStr::from("t"),
            &source,
            args,
            &root,
            &global_state,
        )
        .unwrap();
        match result {
            Value::Struct(s) => {
                assert!(s.get("x") == Some(Value::from(5i128)));
                assert!(s.get("y") == Some(Value::from("hi")));
            }
            other => panic!("expected a struct, got {:?}", other.value_type()),
        }
    }

    /// Like a builtin's `#[signature]`, and unlike a closure: unnamed arguments fill
    /// defaulted parameters too, in order, skipping any given by name.
    #[test]
    fn unnamed_arguments_fill_defaulted_parameters_in_order() {
        let root = Scope::create_root();
        let global_state = test_global_state();
        let sig = parse_signature(
            r#"{"short_help": "t", "parameters": [
            {"name": "x", "type": "string"},
            {"name": "y", "type": "string", "default": "y0"},
            {"name": "z", "type": "string", "default": "z0"},
            {"name": "w", "type": "string", "default": "w0"}
        ]}"#,
        )
        .unwrap();
        let source = Source::new(SourceType::Input, Arc::from(""));
        let args = vec![
            Argument::unnamed(Value::from("x1"), &source),
            Argument::named("y", Value::from("y1"), &source),
            Argument::unnamed(Value::from("z1"), &source),
        ];
        let result = bind_native_arguments(
            &sig.parameters,
            &AnyStr::from("t"),
            &source,
            args,
            &root,
            &global_state,
        )
        .unwrap();
        match result {
            Value::Struct(s) => {
                assert!(s.get("x") == Some(Value::from("x1")));
                assert!(s.get("y") == Some(Value::from("y1")));
                assert!(s.get("z") == Some(Value::from("z1")));
                assert!(s.get("w") == Some(Value::from("w0")));
            }
            other => panic!("expected a struct, got {:?}", other.value_type()),
        }
    }

    /// Binds `args` against a signature with parameters `x` (required string), `y`
    /// (string, default "y0", allowed "y0"/"y1") and `n` (integer, default 1, allowed
    /// 1/2).
    fn bind_xyn(args: Vec<Argument>) -> CrushResult<Value> {
        let root = Scope::create_root();
        let global_state = test_global_state();
        let sig = parse_signature(
            r#"{"short_help": "t", "parameters": [
            {"name": "x", "type": "string"},
            {"name": "y", "type": "string", "default": "y0", "allowed": ["y0", "y1"]},
            {"name": "n", "type": "integer", "default": 1, "allowed": [1, 2]}
        ]}"#,
        )
        .unwrap();
        let source = Source::new(SourceType::Input, Arc::from(""));
        bind_native_arguments(&sig.parameters, &AnyStr::from("t"), &source, args, &root, &global_state)
    }

    fn src() -> Source {
        Source::new(SourceType::Input, Arc::from(""))
    }

    #[test]
    fn too_many_positional_arguments_are_rejected() {
        let s = src();
        let args = vec![
            Argument::unnamed(Value::from("x1"), &s),
            Argument::unnamed(Value::from("y1"), &s),
            Argument::unnamed(Value::from(2i128), &s),
            Argument::unnamed(Value::from("extra"), &s),
        ];
        let err = bind_xyn(args).err().expect("a fourth positional should be rejected");
        assert!(err.message().contains("Stray unnamed argument"), "{}", err.message());
    }

    #[test]
    fn a_positional_of_the_wrong_type_in_a_defaulted_slot_is_rejected() {
        let s = src();
        let args = vec![
            Argument::unnamed(Value::from("x1"), &s),
            Argument::unnamed(Value::from(5i128), &s),
        ];
        let err = bind_xyn(args).err().expect("an integer can't bind to string `y`");
        assert!(err.message().contains("Wrong type"), "{}", err.message());
    }

    #[test]
    fn a_value_outside_allowed_is_rejected_with_the_builtin_message() {
        let s = src();
        let err = bind_xyn(vec![
            Argument::unnamed(Value::from("x1"), &s),
            Argument::named("y", Value::from("bogus"), &s),
        ])
        .err()
        .unwrap();
        assert_eq!(err.message(), r#"Only the following values are allowed: ["y0", "y1"]"#);

        let err = bind_xyn(vec![
            Argument::unnamed(Value::from("x1"), &s),
            Argument::named("n", Value::from(7i128), &s),
        ])
        .err()
        .unwrap();
        assert_eq!(err.message(), "Only the following values are allowed: [1, 2]");
    }

    #[test]
    fn allowed_values_and_defaults_are_accepted() {
        let s = src();
        assert!(bind_xyn(vec![Argument::unnamed(Value::from("x1"), &s)]).is_ok());
        assert!(
            bind_xyn(vec![
                Argument::unnamed(Value::from("x1"), &s),
                Argument::unnamed(Value::from("y1"), &s),
                Argument::unnamed(Value::from(2i128), &s),
            ])
            .is_ok()
        );
    }

    #[test]
    fn a_missing_required_argument_is_rejected() {
        let root = Scope::create_root();
        let global_state = test_global_state();
        let sig = parse_signature(
            r#"{"short_help": "t", "parameters": [
            {"name": "x", "type": "integer"}
        ]}"#,
        )
        .unwrap();
        let source = Source::new(SourceType::Input, Arc::from(""));
        assert!(
            bind_native_arguments(
                &sig.parameters,
                &AnyStr::from("t"),
                &source,
                vec![],
                &root,
                &global_state,
            )
            .is_err()
        );
    }

    #[test]
    fn running_only_never_starts_a_helper() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir()
            .join(format!("crush_native_running_only_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("started");
        let _ = std::fs::remove_file(&marker);
        let helper = dir.join("t.helper");
        // A redirection, not `touch`: tests elsewhere in this crate point the
        // process-wide `PATH` at scratch directories, and the helper inherits it.
        std::fs::write(&helper, format!("#!/bin/sh\n: > '{}'\n", marker.display())).unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let sig = parse_signature(
            r#"{"short_help": "t", "parameters": [], "output": {"kind": "known", "type": "integer"},
                "helper": "t.helper", "dynamic_output": true}"#,
        )
        .unwrap();
        let cmd = NativeCommand::native_command(
            AnyStr::from("t"),
            sig,
            dir.join("t.exec"),
            vec![],
            Some(HelperSpec {
                path: helper.clone(),
                dynamic_output: true,
                custom_completion: false,
            }),
        );
        let is_static = |r: Option<CrushResult<OutputType>>| {
            matches!(r, Some(Ok(OutputType::Known(ValueType::Integer))))
        };

        let result = cmd.dynamic_output_with(&HelperAccess::RunningOnly, None, PipeInputType::None, &[]);
        assert!(is_static(result));
        assert!(!marker.exists());

        // The same helper is started when the caller may start one.
        let pool = crate::lang::helper::pool::HelperPool::new();
        let result =
            cmd.dynamic_output_with(&HelperAccess::Validation(&pool), None, PipeInputType::None, &[]);
        assert!(is_static(result));
        assert!(marker.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn completing_command(custom_completion: bool) -> NativeCommand {
        let sig = parse_signature(
            r#"{"short_help": "t", "parameters": [{"name": "mode", "type": "string"}],
                "helper": "t.helper", "dynamic_output": true}"#,
        )
        .unwrap();
        NativeCommand::native_command(
            AnyStr::from("t"),
            sig,
            PathBuf::from("/fake/t.exec"),
            vec![],
            Some(HelperSpec {
                path: PathBuf::from("/fake/t.helper"),
                dynamic_output: true,
                custom_completion,
            }),
        )
    }

    /// A pool whose every helper answers each request with `answer(request)`, and
    /// counts its starts.
    fn answering_pool(
        answer: impl Fn(&HelperRequest) -> CrushResult<Value> + Send + Sync + 'static,
    ) -> (HelperPool, Arc<std::sync::atomic::AtomicUsize>) {
        use crate::lang::helper::client::HelperClient;
        use crate::lang::helper::serve::serve_on;
        use std::os::unix::net::UnixStream;
        let answer = Arc::new(answer);
        let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let s = starts.clone();
        let pool = HelperPool::with_starter(Box::new(move |_: &std::path::Path| {
            s.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (client_write, helper_read) = UnixStream::pair().unwrap();
            let (helper_write, client_read) = UnixStream::pair().unwrap();
            let a = answer.clone();
            std::thread::spawn(move || {
                let _ = serve_on(helper_read, helper_write, move |req, resp| resp.reply(a(&req)));
            });
            HelperClient::from_streams(Box::new(client_write), Box::new(client_read), None)
        }));
        (pool, starts)
    }

    fn mode_candidates(req: &HelperRequest) -> CrushResult<Value> {
        match &req.kind {
            HelperRequestKind::Complete { parameter, prefix } => {
                assert_eq!(parameter.as_deref(), Some("mode"));
                assert_eq!(prefix, "e");
                assert_eq!(req.command, "t");
                assert_eq!(req.arguments.len(), 1);
                let candidate = Value::Struct(Struct::new(
                    vec![("value", Value::from("empty")), ("description", Value::from("d"))],
                    None,
                ));
                Ok(Value::List(Arc::new(crate::lang::data::list::List::new(
                    ValueType::Any,
                    vec![candidate],
                ))))
            }
            _ => panic!("expected a complete request"),
        }
    }

    fn one_argument() -> Vec<ValidationArgument> {
        vec![ValidationArgument {
            argument_type: Some("x".to_string()),
            switch_style: crate::lang::argument::SwitchStyle::None,
            value: ArgumentValue::Value(Value::from("a")),
            source: Source::new(SourceType::Input, Arc::from("")),
        }]
    }

    /// Starts the test command's helper in `pool`, as an earlier Tab or highlighting
    /// would have: completion itself never waits for a start.
    fn started(pool: HelperPool) -> HelperPool {
        assert!(pool.get_or_start(std::path::Path::new("/fake/t.helper")).is_some());
        pool
    }

    /// Spec anti-goal: a helper must never make Tab hang. With no helper running yet,
    /// completion starts one in the background and gives static completion this time.
    #[test]
    fn completion_never_waits_for_a_helper_to_start() {
        use crate::lang::helper::client::HelperClient;
        use crate::lang::helper::serve::serve_on;
        use std::os::unix::net::UnixStream;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};
        let starts = Arc::new(AtomicUsize::new(0));
        let s = starts.clone();
        let pool = HelperPool::with_starter(Box::new(move |_: &std::path::Path| {
            s.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(1500));
            let (client_write, helper_read) = UnixStream::pair().unwrap();
            let (helper_write, client_read) = UnixStream::pair().unwrap();
            std::thread::spawn(move || {
                let _ = serve_on(helper_read, helper_write, |req, resp| resp.reply(mode_candidates(&req)));
            });
            HelperClient::from_streams(Box::new(client_write), Box::new(client_read), None)
        }));
        let begun = Instant::now();
        assert!(
            completing_command(true)
                .custom_completions_in(Some(&pool), Some("mode"), "e", &one_argument())
                .is_none()
        );
        assert!(begun.elapsed() < Duration::from_millis(1000), "{:?}", begun.elapsed());
        // The helper was started in the background, and answers once it's running.
        let deadline = Instant::now() + Duration::from_secs(10);
        let c = loop {
            if let Some(c) = completing_command(true).custom_completions_in(
                Some(&pool),
                Some("mode"),
                "e",
                &one_argument(),
            ) {
                break c;
            }
            assert!(Instant::now() < deadline, "the background start never finished");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(c.len(), 1);
        assert_eq!(starts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn helper_completions_are_candidates() {
        let pool = started(answering_pool(mode_candidates).0);
        let c = completing_command(true)
            .custom_completions_in(Some(&pool), Some("mode"), "e", &one_argument())
            .unwrap();
        assert_eq!(c.len(), 1);
        assert!(c[0].value == Value::from("empty"));
        assert_eq!(c[0].description.as_deref(), Some("d"));
    }

    #[test]
    fn a_malformed_or_error_completion_answer_is_none() {
        let pool = started(answering_pool(|_| Ok(Value::from("not a list"))).0);
        assert!(
            completing_command(true)
                .custom_completions_in(Some(&pool), Some("mode"), "e", &[])
                .is_none()
        );
        let pool = started(answering_pool(|_| crate::lang::errors::data_error("no")).0);
        assert!(
            completing_command(true)
                .custom_completions_in(Some(&pool), Some("mode"), "e", &[])
                .is_none()
        );
    }

    #[test]
    fn completion_asks_no_helper_without_custom_completion_or_a_session() {
        let (pool, starts) = answering_pool(mode_candidates);
        assert!(
            completing_command(false)
                .custom_completions_in(Some(&pool), Some("mode"), "e", &[])
                .is_none()
        );
        assert!(
            completing_command(true)
                .custom_completions_in(None, Some("mode"), "e", &[])
                .is_none()
        );
        // No test enables the session pool.
        assert!(completing_command(true).custom_completions(Some("mode"), "e", &[]).is_none());
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    fn long_help_of(json: &str) -> Option<String> {
        let sig = parse_signature(json).unwrap();
        NativeCommand::native_command(AnyStr::from("t"), sig, PathBuf::from("t.exec"), vec![], None)
            .long_help()
    }

    #[test]
    fn long_help_renders_examples_like_a_builtin() {
        // Same text a `#[signature(..., long = "...", example = "...")]` builtin
        // produces: description, a blank line, "# Examples", a blank line, then
        // each example indented by four spaces.
        let help = long_help_of(
            r##"{"short_help": "t", "long_help": ["First line.", "Second line."],
                "examples": ["$t 1", "# a comment", "$t 2"], "parameters": []}"##,
        )
        .unwrap();
        assert!(
            help.starts_with("First line.\nSecond line.\n\n# Examples\n\n    $t 1\n    # a comment\n    $t 2"),
            "{}",
            help
        );
    }

    #[test]
    fn long_help_renders_examples_without_a_description() {
        let help = long_help_of(r#"{"short_help": "t", "examples": ["$t 1"], "parameters": []}"#).unwrap();
        assert!(help.starts_with("# Examples\n\n    $t 1"), "{}", help);
    }

    #[test]
    fn long_help_without_examples_has_no_examples_section() {
        let help = long_help_of(r#"{"short_help": "t", "long_help": ["Only."], "parameters": []}"#).unwrap();
        assert!(help.starts_with("Only."), "{}", help);
        assert!(!help.contains("# Examples"), "{}", help);
    }
}
