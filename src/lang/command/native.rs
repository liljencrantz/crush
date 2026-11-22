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
//! forwarded pipeline input) and reading the response run concurrently, on their own
//! threads, rather than one sequentially gated behind the other -- see the comments in
//! `eval` itself for why: a child whose response is larger than the OS pipe buffer, or
//! whose own input is, deadlocks otherwise. Meanwhile `eval`'s own thread races the
//! child's exit against crush's job control (`StreamControlMessage`) via
//! `wait_for_native_child` below, concurrently with both of those -- see that
//! function's own doc comment for how it relates to (and deliberately differs from)
//! `cmd.rs`'s own `wait_for_child_inner`.

use crate::lang::any_str::AnyStr;
use crate::lang::argument::{Argument, ArgumentDefinition};
use crate::lang::ast::source::Source;
use crate::lang::command::closure::bind_arguments;
use crate::lang::command::native_exec::{spawn_native_command, verify_exec_file};
use crate::lang::command::{
    BoundCommand, Command, CrushCommand, NativeSignature, OutputType, Parameter,
};
use crate::lang::data::r#struct::Struct;
use crate::lang::errors::{CrushError, CrushResult, error, serialization_error, terminate};
use crate::lang::help::Help;
use crate::lang::job_control::{ChannelBasedController, StreamControlMessage};
use crate::lang::serialization::SerializationState;
use crate::lang::serialization::model::Element;
use crate::lang::serialization::{read_native_response, serialize_writer, write_native_request};
use crate::lang::state::contexts::{CommandContext, EvalContext};
use crate::lang::state::global_state::GlobalState;
use crate::lang::state::scope::{Scope, ScopeType};
use crate::lang::value::{Value, ValueType};
use crossbeam::channel::{Receiver, bounded, select};
use nix::sys::signal;
use nix::unistd::Pid;
use std::fmt::{Display, Formatter};
use std::path::PathBuf;
use std::sync::Arc;

/// Binds `arguments` against `signature_data` exactly the way a closure call would (via
/// `bind_arguments`, shared with `Closure`), inside a fresh, throwaway child scope of
/// `parent_scope` -- then reads every one of `signature_data`'s own parameter names back
/// out of that scope and assembles them into a single `Value::Struct`.
///
/// No `CommandContext`/`JobHandle` is needed for this: a plain child scope (`ScopeType::
/// Block`) is enough, since nothing reads the scope back afterward the way `Closure::
/// eval_inner` does (for stack traces) -- there's no need for `ScopeType::Command`
/// bookkeeping here.
///
/// The returned struct deliberately has **no parent** (`Struct::new(..., None)`): a
/// security fix elsewhere in this codebase (restricted deserialization, see the
/// `struct`/`r#struct` module) closed a real bug where a struct's own parent chain could
/// smuggle data past a restricted-deserialization allowlist, and that fix's safety
/// assumption -- that a value built by this trusted argument-binding path never has a
/// parent -- depends on this staying `None` forever. Never add one later, however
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
    bind_arguments(signature_data, name, source, arguments, &mut eval_context)?;

    let mut fields = Vec::with_capacity(signature_data.len());
    for param in signature_data {
        match eval_context.env.get(&param.name)? {
            Some(value) => fields.push((param.name.clone(), value)),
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

/// Races `exit` (the dedicated thread `spawn_native_command` already started, which
/// owns the real child process and reports its eventual exit -- `Ok(())`, or `Err` if
/// waiting on it itself failed at the OS level) against `control` (the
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
fn wait_for_native_child(
    pid: Pid,
    exit: &Receiver<CrushResult<()>>,
    control: &Receiver<StreamControlMessage>,
) -> CrushResult<()> {
    select! {
        recv(exit) -> res => match res {
            Ok(r) => r,
            Err(err) => Err(err.into()),
        },
        recv(control) -> message => match message {
            Ok(StreamControlMessage::Terminate) => {
                let _ = signal::kill(pid, signal::Signal::SIGKILL);
                terminate()
            }
            Ok(StreamControlMessage::Resume) | Ok(StreamControlMessage::ResumeForeground) => {
                wait_for_native_child(pid, exit, control)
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
                wait_for_native_child(pid, exit, control)
            }
            Err(err) => Err(err.into()),
        },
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
}

impl NativeCommand {
    pub fn native_command(
        name: AnyStr,
        signature: NativeSignature,
        exec_path: PathBuf,
    ) -> NativeCommand {
        let signature_string = format!(
            "{} {}",
            name,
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
        let long_help = signature.long_help.join("\n");
        NativeCommand {
            name,
            signature_data: signature.parameters,
            signature_string,
            short_help: signature.short_help,
            long_help,
            output: signature.output,
            exec_path,
        }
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
        // Mirrors `SimpleCommand::long_help`'s own combining of its description with
        // its output type's own "## Output signature" section.
        let output = self.output.format();
        match (self.long_help.is_empty(), output) {
            (false, Some(o)) => Some(format!("{}\n\n{}", self.long_help, o)),
            (false, None) => Some(self.long_help.clone()),
            (true, Some(o)) => Some(o),
            (true, None) => None,
        }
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
        let (pid, mut stdin, stdout, exit_receiver) = spawn_native_command(verified, &context)?;
        let pid = Pid::from_raw(pid as i32);

        // Registered *before* the write/read phase below starts -- not after -- so a
        // child that never finishes reading its own input (and so never produces a
        // response either) can still be `terminate`d through the normal job-control
        // mechanism, rather than being unreachable until this function would otherwise
        // have gotten around to checking for it.
        let (control_sender, control_receiver) = bounded(1);
        context
            .next_command_handle()
            .register(Arc::from(ChannelBasedController::new(control_sender)));

        // Fetched up front -- an ordinary, already-materialized channel receive, not
        // something that itself needs to run concurrently with anything below.
        let input_value = if has_input {
            Some(context.input.recv()?)
        } else {
            None
        };

        // Writing the request (and any forwarded input) and reading the response are
        // each run on their own thread, concurrently with each other and with
        // `wait_for_native_child` below -- never one gated sequentially behind
        // another. Writing everything first and only then blocking on the child's
        // exit before ever reading its response (the previous structure) deadlocks
        // for real whenever either direction's payload is larger than the OS pipe
        // buffer and the child doesn't fully drain/produce until the other side has
        // also started moving (a classic two-pipe deadlock) -- confirmed to actually
        // hang with a realistic ~200KB argument value, see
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

        let response_scope = context.scope.clone();
        let read_handle = std::thread::Builder::new()
            .name("native-command:read-response".to_string())
            .spawn(move || read_native_response(stdout, &response_scope))?;

        // Runs concurrently with both threads above: this is what actually reacts to
        // a `Pause`/`Resume`/`Terminate` job-control message by signaling `pid`
        // directly, for as long as the child is alive, independent of whether the
        // write/read threads above have made any progress yet.
        wait_for_native_child(pid, &exit_receiver, &control_receiver)?;

        let value = read_handle
            .join()
            .map_err(|_| CrushError::from("native command response reader thread panicked".to_string()))??;
        write_handle
            .join()
            .map_err(|_| CrushError::from("native command input writer thread panicked".to_string()))??;

        context.output.send(value)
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

    fn bind_helper(&self, wrapped: &Command, this: Value) -> Command {
        Arc::from(BoundCommand {
            command: wrapped.clone(),
            this,
        })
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
        GlobalState::new(printer, RunMode::NonInteractive).unwrap()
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
}
