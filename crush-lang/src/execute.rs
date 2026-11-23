/// Functions that execute the contents of a string or file as Crush code.
use crate::lang::ast::lexer::LanguageMode;
use crate::lang::ast::source::SourceType::Input;
use crate::lang::ast::source::{Source, SourceType};
use crate::lang::command_invocation::CommandInvocation;
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::job::Job;
use crate::lang::pipe::{ValueSender, empty_channel, immediate_pipeline_value, pipe};
use crate::lang::serialization::{
    deserialize_reader, deserialize_reader_sync, read_native_request,
    read_native_request_restricted, serialize_writer, write_native_response,
};
use crate::lang::state::contexts::JobContext;
use crate::lang::state::global_state::GlobalState;
use crate::lang::state::handles::JobType;
use crate::lang::state::handles::JobType::Background;
use crate::lang::state::scope::Scope;
use crate::lang::value::{Value, ValueDefinition};
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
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

pub fn pup(
    env: Scope,
    mut source: impl Read + Send + 'static,
    global_state: &GlobalState,
) -> CrushResult<()> {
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
    let input = if has_input {
        immediate_pipeline_value(deserialize_reader(source, &env)?)
    } else {
        empty_channel()
    };
    match cmd {
        Value::Command(cmd) => {
            let (snd, recv) = pipe();

            let serializer_handle: JoinHandle<CrushResult<()>> = thread::Builder::new()
                .name("serializer".to_string())
                .spawn(move || {
                    let val = recv.recv()?;
                    serialize_writer(val, std::io::stdout())?.join()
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

            job.eval(JobContext::new(
                input,
                snd.clone(),
                env.clone(),
                global_state.clone(),
                Background,
            ))?;
            global_state.threads().join(global_state.printer());
            let _ = serializer_handle.join();
            Ok(())
        }

        v => command_error(format!(
            "Expected a command, but found value of type `{}`",
            v.value_type()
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
/// separately afterward via `serialize_writer`, since that needs an owned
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
/// - `"fail"`: responds `Err(command_error("fixture failure"))` and exits
///   the process non-zero.
/// - `"crash"`: exits the process immediately via `std::process::exit(1)`
///   without writing anything, to exercise the "native command exited
///   without a response" path on the reading side.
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
pub fn native_fixture(scenario: &str, global_state: &GlobalState) -> CrushResult<()> {
    // Unused for now -- kept for signature symmetry with `pup`/`file`/`string`
    // above, all of which take `&GlobalState`, and in case a future scenario
    // needs it (e.g. to report a warning via `global_state.printer()`).
    let _ = global_state;
    let env = Scope::create_root();
    match scenario {
        "echo" => {
            let (arguments, input) = read_native_request(std::io::stdin(), &env)?;
            let value = input.unwrap_or(arguments);
            write_native_response(Ok(value.clone()), &mut std::io::stdout())?;
            serialize_writer(value, std::io::stdout())?.join()
        }

        "restricted-echo" => {
            let (arguments, input) = read_native_request_restricted(std::io::stdin(), &env)?;
            let value = input.unwrap_or(arguments);
            write_native_response(Ok(value.clone()), &mut std::io::stdout())?;
            serialize_writer(value, std::io::stdout())?.join()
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

