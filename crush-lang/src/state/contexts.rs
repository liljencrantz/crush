use crate::lang::argument::Argument;
use crate::lang::ast::source::Source;
use crate::lang::data::table::ColumnType;
use crate::lang::errors::{CrushResult, data_error};
use crate::lang::pipe::{
    Stream, TableOutputStream, ValueReceiver, ValueSender, black_hole, empty_channel,
};
use crate::lang::state::global_state::GlobalState;
use crate::lang::state::handles::JobType::Background;
use crate::lang::state::handles::{CommandHandle, JobHandle, JobType};
use crate::lang::state::id::JobId;
use crate::lang::state::scope::Scope;
use crate::lang::value::Value;
use std::mem::swap;

/**
The data needed to be passed around while calling eval on a ValueDefinition.
 */
pub struct EvalContext {
    pub env: Scope,
    pub global_state: GlobalState,
    /// The job this expression is being evaluated as part of, if any, and *that job's
    /// own* `backgrounded` status (see `JobData::backgrounded`) -- e.g. a command
    /// substitution (`$(...)`) evaluated while resolving an argument gets the enclosing
    /// job as its parent, so a `exit`/`jobs` check run from *inside* the
    /// substitution can recognize it as nested rather than a genuinely separate,
    /// unrelated job. `None` for contexts with no enclosing job (e.g. compiling a
    /// closure's parameter-list default values, which happens outside of running any
    /// particular job).
    ///
    /// The `backgrounded` bool travels alongside the id, read once while the parent's
    /// own `JobHandle` this was built from is still guaranteed live (see
    /// `From<&JobContext>`/`From<&CommandContext>` below), rather than left for
    /// `GlobalState::create_nested_job_handle` to re-derive later via a lookup into the
    /// global job table keyed by that bare id -- a lookup that can already find nothing
    /// if the parent job has since finished and nothing else was holding it alive,
    /// since `remove_finished_jobs` prunes a dead job's entry the moment its last
    /// `JobHandle` clone drops, immediately before any new job (including this one) is
    /// created. Confirmed directly: a child job created just after its parent's own
    /// dispatch already returned could silently lose `backgrounded` this way, which
    /// then silently skips the one-time `terminated_snapshot` a signal-killed
    /// backgrounded `cmd` relies on `jobs` ever reporting it as `Terminated` at all.
    parent: Option<(JobId, bool)>,
}

impl EvalContext {
    pub fn new(env: Scope, global_state: GlobalState, parent: Option<(JobId, bool)>) -> EvalContext {
        EvalContext {
            env,
            global_state,
            parent,
        }
    }

    pub fn job_context(&self, input: ValueReceiver, output: ValueSender) -> JobContext {
        match self.parent {
            Some((parent, backgrounded)) => JobContext::new_nested(
                input,
                output,
                self.env.clone(),
                self.global_state.clone(),
                Background,
                parent,
                backgrounded,
            ),
            None => JobContext::new(
                input,
                output,
                self.env.clone(),
                self.global_state.clone(),
                Background,
            ),
        }
    }

    pub fn with_scope(&self, env: &Scope) -> EvalContext {
        EvalContext {
            env: env.clone(),
            global_state: self.global_state.clone(),
            parent: self.parent,
        }
    }
}

impl From<&JobContext> for EvalContext {
    fn from(c: &JobContext) -> Self {
        // Read now, while `c.handle` -- a live clone -- guarantees this job's own
        // `data.jobs` entry can't have been pruned yet (see `EvalContext::parent`'s own
        // doc comment for the race this avoids).
        let backgrounded = c.global_state.is_backgrounded(c.handle.id());
        EvalContext::new(
            c.scope.clone(),
            c.global_state.clone(),
            Some((c.handle.id(), backgrounded)),
        )
    }
}

impl From<&CommandContext> for EvalContext {
    fn from(c: &CommandContext) -> Self {
        let backgrounded = c.global_state.is_backgrounded(c.handle.job_handle.id());
        EvalContext::new(
            c.scope.clone(),
            c.global_state.clone(),
            Some((c.handle.job_handle.id(), backgrounded)),
        )
    }
}

/**
The data needed to be passed around while executing a job.
 */
#[derive(Clone)]
pub struct JobContext {
    pub input: ValueReceiver,
    pub output: ValueSender,
    pub scope: Scope,
    pub global_state: GlobalState,
    pub handle: JobHandle,
    pub job_type: JobType,
    /// True only for the final stage of a job that's neither backgrounded (no trailing
    /// `&`) nor paused mid-flight -- i.e. only when the thread that dispatched this
    /// stage is genuinely going to block waiting for it, not go on to read another
    /// line/expression in the meantime. Set via `with_io_foreground`, only at the one
    /// call site in `Job::eval` where that's actually true; every other job/stage
    /// defaults to `false`. This is what lets `cmd` (see cmd.rs) safely hand the real
    /// controlling terminal over to an external command like `emacs` and reclaim it
    /// afterwards, without risking handing it to a job whose caller is about to try
    /// reading that same terminal again immediately -- which would just make *that*
    /// caller (e.g. crush's own prompt) the one that gets stopped by the kernel instead.
    pub foreground: bool,
    /// The whole invocation being run, as written (`$list.collect value`), set by
    /// `CommandInvocation::eval` and copied into its `CommandContext`; see
    /// `CommandContext::invocation`.
    pub invocation: Option<Source>,
}

impl JobContext {
    pub fn new(
        input: ValueReceiver,
        output: ValueSender,
        env: Scope,
        global_state: GlobalState,
        job_type: JobType,
    ) -> JobContext {
        JobContext {
            input,
            output,
            scope: env,
            handle: global_state.create_job_handle(job_type),
            global_state,
            job_type: job_type,
            foreground: false,
            invocation: None,
        }
    }

    /// Like `new`, but for a job that's nested inside another one already being
    /// evaluated (e.g. a closure/block body run as part of `parent`), rather than a
    /// fresh top-level statement. Recording `parent` lets job-related checks (like
    /// `exit`'s running-jobs check) recognize an ancestor job as not being a
    /// genuinely separate, unrelated one.
    pub fn new_nested(
        input: ValueReceiver,
        output: ValueSender,
        env: Scope,
        global_state: GlobalState,
        job_type: JobType,
        parent: JobId,
        parent_backgrounded: bool,
    ) -> JobContext {
        JobContext {
            input,
            output,
            scope: env,
            handle: global_state.create_nested_job_handle(job_type, parent, parent_backgrounded),
            global_state,
            job_type,
            foreground: false,
            invocation: None,
        }
    }

    /// See the `invocation` field.
    pub fn with_invocation(self, invocation: Source) -> JobContext {
        JobContext {
            invocation: Some(invocation),
            ..self
        }
    }

    pub fn set_name(&self, source: Source) {
        self.handle.set_name(source);
    }

    pub fn with_io(&self, input: ValueReceiver, output: ValueSender) -> JobContext {
        JobContext {
            input,
            output,
            scope: self.scope.clone(),
            global_state: self.global_state.clone(),
            handle: self.handle.clone(),
            job_type: self.job_type,
            foreground: false,
            invocation: None,
        }
    }

    /// Like `with_io`, but marks this as the final stage of a job that isn't
    /// backgrounded and isn't paused -- see `JobContext::foreground`'s own doc comment
    /// for exactly what that means and why it matters.
    pub fn with_io_foreground(&self, input: ValueReceiver, output: ValueSender) -> JobContext {
        let mut ctx = self.with_io(input, output);
        ctx.foreground = true;
        ctx
    }

    pub fn command_context(
        &self,
        source: &Source,
        arguments: Vec<Argument>,
        this: Option<Value>,
    ) -> CrushResult<CommandContext> {
        self.command_context_with_handle(source, arguments, this, self.handle.next_command_handle())
    }

    /// Like `command_context`, but for a `CommandInvocation` that already minted its
    /// own `CommandHandle` up front (see `CommandInvocation::eval`) instead of letting
    /// this method mint a fresh one -- so that whichever thread ends up actually
    /// dispatching the command (the calling thread, or a worker `CommandInvocation::eval`
    /// itself spawned) registers its job-control controller under that exact same id,
    /// not a second, merely-coincidentally-equal one minted here moments later.
    pub fn command_context_with_handle(
        &self,
        source: &Source,
        arguments: Vec<Argument>,
        this: Option<Value>,
        handle: CommandHandle,
    ) -> CrushResult<CommandContext> {
        Ok(CommandContext {
            arguments,
            this,
            input: self.input.clone(),
            output: self.output.clone(),
            scope: self.scope.clone(),
            handle,
            global_state: self.global_state.clone(),
            source: source.clone(),
            job_type: self.job_type,
            foreground: self.foreground,
            invocation: self.invocation.clone(),
        })
    }
}

/**
The data needed to be passed into a command when executing it.
 */
#[derive(Clone)]
pub struct CommandContext {
    pub input: ValueReceiver,
    pub output: ValueSender,
    pub arguments: Vec<Argument>,
    pub scope: Scope,
    pub this: Option<Value>,
    pub global_state: GlobalState,
    pub source: Source,
    handle: CommandHandle,
    pub job_type: JobType,
    /// See `JobContext::foreground`'s doc comment -- copied through from there via
    /// `JobContext::command_context`.
    pub foreground: bool,
    /// The whole invocation, as written, when this context was made for one
    /// (`CommandInvocation::eval`): `source` is only the command's own name.
    invocation: Option<Source>,
}

impl CommandContext {
    /**
    Return an empty new Command context with the specified scope and state.
     */
    pub fn new(
        scope: &Scope,
        state: &GlobalState,
        source: &Source,
        id: CommandHandle,
        job_type: JobType,
    ) -> CommandContext {
        CommandContext {
            input: empty_channel(),
            output: black_hole(),
            arguments: Vec::new(),
            scope: scope.clone(),
            this: None,
            global_state: state.clone(),
            source: source.clone(),
            handle: id,
            job_type,
            foreground: false,
            invocation: None,
        }
    }

    /**
    Clear the argument vector and return the original.

    This is useful when you want to parse the argument vector without consuming the whole context.
     */
    pub fn remove_arguments(&mut self) -> Vec<Argument> {
        let mut tmp = Vec::new(); // This does not cause a memory allocation
        swap(&mut self.arguments, &mut tmp);
        tmp
    }

    /**
    Return a new Command context with the same source, scope and state, but otherwise empty.
     */
    pub fn empty(&self) -> CommandContext {
        CommandContext {
            input: empty_channel(),
            output: black_hole(),
            arguments: Vec::new(),
            scope: self.scope.clone(),
            this: None,
            source: self.source.clone(),
            global_state: self.global_state.clone(),
            handle: self.handle.clone(),
            job_type: self.job_type,
            foreground: self.foreground,
            // For running some other command, which this invocation doesn't describe.
            invocation: None,
        }
    }

    /**
    Return a new Command context that is identical to this one but with a different argument vector.
     */
    pub fn with_args(self, arguments: Vec<Argument>, this: Option<Value>) -> CommandContext {
        CommandContext {
            arguments,
            this,
            ..self
        }
    }

    /**
    Return a new Command context that is identical to this one but with a different output sender.
     */
    pub fn with_output(self, sender: ValueSender) -> CommandContext {
        CommandContext {
            output: sender,
            ..self
        }
    }

    /**
    Return a new Command context that is identical to this one but with a different output sender.
     */
    pub fn with_scope(self, scope: Scope) -> CommandContext {
        CommandContext { scope, ..self }
    }

    /**
    Return a new Command context that is identical to this one but with a different input receiver.
     */
    pub fn with_input(self, input: ValueReceiver) -> CommandContext {
        CommandContext { input, ..self }
    }

    pub fn command_handle(&self) -> &CommandHandle {
        &self.handle
    }

    pub fn next_command_handle(&self) -> CommandHandle {
        self.handle.job_handle.next_command_handle()
    }

    /// The command's input as a stream of rows. A command that needs one and got nothing
    /// at all (nothing piped in: `sum value` alone, or first in a `$(...)`) gets an error
    /// saying so, rather than "`empty` is not streamable".
    pub fn input_stream(&self) -> CrushResult<Stream> {
        match self.input.recv()? {
            Value::Empty if !self.input.is_pipeline() => self.no_input_error(),
            v => v.stream(&self.handle),
        }
    }

    /// The error for a command that reads a stream from its input and got nothing at
    /// all: a plain `Value::Empty` that didn't come down a pipeline. For a command that
    /// reads its input itself rather than through `input_stream` (`count`).
    pub fn no_input_error<T>(&self) -> CrushResult<T> {
        // The command as written: the whole invocation if known, else its name
        // extended to its last argument, if it hasn't consumed them yet.
        let invocation = match (&self.invocation, self.arguments.last()) {
            (Some(invocation), _) => invocation.clone(),
            (None, Some(last)) => self.source.extended_to(&last.source),
            (None, None) => self.source.clone(),
        };
        data_error(no_input_message(
            &invocation.text().to_string(),
            self.input.in_substitution(),
        ))
    }

    pub fn initialize_output(&self, types: &[ColumnType]) -> CrushResult<TableOutputStream> {
        let (interruptible, controller) = self.output.initialize(types)?.interruptible();
        self.handle.register(controller);
        Ok(interruptible)
    }
}

/// The error for a command that reads a stream from its input but was given no input:
/// `invocation` is the command as written (`sum value`).
fn no_input_message(invocation: &str, in_substitution: bool) -> String {
    let invocation = single_line(invocation);
    let mut msg = format!(
        "Got no input: this command reads a stream from its input, e.g. `... | {}`.",
        invocation
    );
    if in_substitution {
        msg.push_str(&format!(
            " A `$(...)` substitution runs right away, with nothing piped into it. To give \
             another command something to run later on its own input (like `group`'s \
             aggregations), pass a closure instead: `{{{}}}`.",
            invocation
        ));
    }
    msg
}

/// `invocation` on one line: each line continuation (`\` + newline + indentation)
/// becomes a single space.
fn single_line(invocation: &str) -> String {
    let mut res = String::new();
    let mut rest = invocation;
    while let Some(idx) = rest.find('\\') {
        let after = &rest[idx + 1..];
        let newline = if after.starts_with('\n') {
            Some(1)
        } else if after.starts_with("\r\n") {
            Some(2)
        } else {
            None
        };
        match newline {
            Some(len) => {
                res.push_str(rest[..idx].trim_end());
                res.push(' ');
                rest = after[len..].trim_start();
            }
            None => {
                // Not a continuation: keep the backslash and whatever it escapes.
                let escaped = after.chars().next().map(|c| c.len_utf8()).unwrap_or(0);
                res.push_str(&rest[..idx + 1 + escaped]);
                rest = &after[escaped..];
            }
        }
    }
    res.push_str(rest);
    res
}

#[cfg(test)]
mod no_input_tests {
    use super::{no_input_message, single_line};

    #[test]
    fn continuations_are_collapsed() {
        assert_eq!(single_line("where {$x == 1} \\\n    | head"), "where {$x == 1} | head");
        assert_eq!(single_line("sum\\\r\n\t value"), "sum value");
        assert_eq!(single_line("echo \\\\ \\n sum value"), "echo \\\\ \\n sum value");
        assert_eq!(single_line("echo \\\\\n"), "echo \\\\\n");
    }

    #[test]
    fn only_a_substitution_gets_the_closure_hint() {
        assert_eq!(
            no_input_message("sum cpu", false),
            "Got no input: this command reads a stream from its input, e.g. `... | sum cpu`."
        );
        let m = no_input_message("sum cpu", true);
        assert!(m.ends_with("pass a closure instead: `{sum cpu}`."), "{}", m);
    }
}
