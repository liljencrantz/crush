mod bound;
mod closure;
mod native;
// `pub(crate)`, not private, so `crate::lang::modules`'s own discovery-time `.signature`
// trust pre-check (see that module's `load_native_command_file`) can reuse
// `is_root_owned_and_not_group_world_writable`/`has_setuid_bit` directly instead of
// duplicating them -- the only two items in here it needs; everything else about real
// invocation-time exec stays internal to this crate the same way it always has.
pub(crate) mod native_exec;
mod native_signature;

pub use native_signature::{
    NativeSignature, parse_signature, value_type_from_json, value_type_to_json,
};

use crate::lang::any_sequence::AnySequence;
use crate::lang::any_str::AnyStr;
use crate::lang::argument::{ArgumentDefinition, ArgumentValue, ValidationArgument};
use crate::lang::ast::source::Source;
use crate::lang::ast::tracked_string::TrackedString;
use crate::lang::completion::Completion;
use crate::lang::completion::parse::PartialCommandResult;
use crate::lang::errors::{CrushResult, CrushResultExtra, data_error, error};
use crate::lang::help::Help;
use crate::lang::helper::pool::HelperAccess;
use crate::lang::helper::protocol::Candidate;
use crate::lang::job::Job;
use crate::lang::serialization::model::{Element, element};
use crate::lang::serialization::{DeserializationState, Serializable, SerializationState, element_at};
use crate::lang::serialization::capture::Discovery;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::global_state::GlobalState;
use crate::lang::util::repr::{Repr, ReprExt};
use crate::lang::state::scope::Scope;
use crate::lang::value::{Value, ValueDefinition, ValueType};
use bound::BoundCommand;
use closure::Closure;
pub use closure::bind_parameter_values;
pub(crate) use closure::{DEFAULT_OF_PARAMETER, wrong_type_message};
pub use native::NativeCommand;
use std::fmt::{Display, Formatter};
use std::path::PathBuf;
use std::sync::Arc;

pub type Command = Arc<dyn CrushCommand + Send + Sync>;

/// What type of output a given command will pass on to the next command in the pipeline
#[derive(Clone, Debug)]
pub enum OutputType {
    /// The type of output is not specified, perhaps because it is not known until the command is run
    Unknown,
    /// The command always returns an output of the same type as it passed in
    Known(ValueType),
    /// The output of this command is some type of stream with an identical structure to the input
    /// stream. The exact signature may change, i.e. a table of integers might be passed through as
    /// a table_input_stream of integers.
    Passthrough,
}

/// What's flowing into a command via the pipe when its `dynamic_output` function runs.
/// Distinct from `OutputType`: `OutputType` always describes something being produced,
/// so it has no way to say "nothing is piped in at all", which is the common case for a
/// job's first stage.
#[derive(Clone, Debug)]
pub enum PipeInputType {
    /// This command is the first stage of a job; nothing is piped into it.
    None,
    /// Something is piped in, but its type isn't known.
    Unknown,
    /// Something of this exact type is piped in.
    Known(ValueType),
}

/// A function a command can optionally supply (see `CrushCommand::dynamic_output`) that
/// computes the command's real output type from the pipe's input type and its own
/// arguments -- for commands whose output signature depends on how they were called
/// (e.g. which named arguments were given), unlike the static `output = Known(...)`
/// declared in `#[signature(...)]`, which is always used for documentation/completion.
/// `receiver` carries the invocation's own `this` (for a method call, `parent` in
/// `parent.method(...)`) at whatever knowledge level the validator has for it -- the
/// same three-way split as any argument (`ArgumentValue::Value`/`Type`/`Unknown`),
/// `None` when the command isn't a method call at all (no receiver exists). Needed by
/// e.g. `string.format`'s own `dynamic_output`, which validates its *receiver* (the
/// format string itself), not one of its arguments.
pub type DynamicOutputFn = fn(
    receiver: Option<ArgumentValue>,
    pipe_input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType>;

/// A function a command can optionally supply (see `CrushCommand::complete`) that
/// completes this command's invocation as a single unit, rather than one argument's
/// value at a time the way `Parameter.complete`/`#[custom_completion(...)]` already
/// does. `cmd`'s own hook (shelling out to `fish --do-complete`) is the first user:
/// an external program's own argument structure -- subcommands, flags, which flags
/// take a value -- isn't something crush's generic, per-argument completion logic
/// could ever know, since `cmd`'s own signature just takes "the external command,
/// then its arguments" with no idea what those arguments mean to that program.
/// Deliberately the same shape as `Parameter.complete`'s own function pointer type
/// (not a distinct signature) -- both are "given what's been typed so far, append
/// completions to `res`".
pub type CommandCompletionFn =
    fn(cmd: &PartialCommandResult, cursor: usize, scope: &Scope, res: &mut Vec<Completion>) -> CrushResult<()>;

/// A small utility to help bind a command to a value.
pub trait CommandBinder {
    fn bind(&self, value: Value) -> Command;
}

impl CommandBinder for Command {
    fn bind(&self, value: Value) -> Command {
        self.bind_helper(self, value)
    }
}

impl OutputType {
    fn calculate<'a>(&'a self, input: &'a OutputType) -> Option<&'a ValueType> {
        match self {
            OutputType::Unknown => None,
            OutputType::Known(t) => Some(t),
            OutputType::Passthrough => input.calculate(&OutputType::Unknown),
        }
    }

    fn format(&self) -> Option<String> {
        match self {
            OutputType::Unknown => None,
            OutputType::Known(t) => Some(format!("## Output signature\n\n{}", format_output_type(t))),
            OutputType::Passthrough => {
                Some("## Output signature\n\nA stream with the same columns as the input".to_string())
            }
        }
    }
}

/// Renders a command's known output type for its help text. A table stream/table's
/// column signature is rendered as prose with one bullet per column (mirroring how a
/// command's own arguments are listed just above this in the same help text) instead of
/// the compact `name=type` form `t`'s own `Display` produces -- that form is fine as a
/// one-line synopsis, but has no room for what each column actually means. Anything else
/// keeps the plain, indented single-line form every other output type already used.
fn format_output_type(t: &ValueType) -> String {
    let (kind, columns) = match t {
        ValueType::TableInputStream(columns) => ("table input stream", columns),
        ValueType::TableOutputStream(columns) => ("table output stream", columns),
        ValueType::Table(columns) => ("table", columns),
        _ => return format!("    {}", t),
    };
    let mut lines = vec![format!("A {} with the following columns", kind)];
    for c in columns.iter() {
        lines.push(format!("* `{}` ({}) {}", c.name(), c.cell_type, c.help()));
    }
    lines.join("\n")
}

pub trait CrushCommand: Help + Display {
    /// Execute this command with the specified context
    fn eval(&self, context: CommandContext) -> CrushResult<()>;
    /// True if there is a chance that invoking this command will block the thread.
    /// Takes only `arguments` (their own AST shape, e.g. whether one is itself a
    /// substitution), never a `Scope` -- resolving *which* command this even is
    /// already happened once, at `CommandInvocation` construction time (see that
    /// type's `can_block` field), not here.
    fn might_block(&self, arguments: &[ArgumentDefinition]) -> bool;
    /// Whether this command's own implementation ever reads `CommandContext::scope`
    /// during its execution -- conservatively `true` by default, so every existing
    /// command keeps today's exact behavior unless explicitly audited and marked
    /// otherwise via `#[signature(..., needs_scope = false, ...)]`. A command marked
    /// `false` here is a static, permanent guarantee about its own source, not a
    /// runtime guess about whether anything still wants its output -- see
    /// `eval_command`'s own doc comment in `command_invocation.rs` for what this
    /// enables and why it's a real fix (not a heuristic) for the class of command it
    /// actually covers.
    fn needs_scope(&self) -> bool {
        true
    }
    /// The name of this command
    fn name(&self) -> AnyStr;
    /// Write this completion into pup format
    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize>;
    /// Hands every value this command holds that pup would write to `discovery`
    /// (see `serialization::capture`). Nothing, for a command written as its path.
    fn discover(&self, _discovery: &mut Discovery) -> CrushResult<()> {
        Ok(())
    }
    /// A helper method that binds this command to be a method of the specified object.
    /// `BoundCommand` is the only implementor that overrides this -- rebinding there
    /// means replacing the existing binding's `this` while keeping its own wrapped
    /// `command` (`self.command`, not `wrapped`), rather than wrapping `wrapped` again.
    fn bind_helper(&self, wrapped: &Command, this: Value) -> Command {
        Arc::from(BoundCommand {
            command: wrapped.clone(),
            this,
        })
    }
    /// The return type of this command, if known. Owned rather than borrowed: a
    /// future implementor may need to compute this freshly per call (e.g. a closure
    /// using `input`'s own column names, which aren't known at closure-creation
    /// time, to refine its cached return type), which a borrow tied to `&self`
    /// couldn't express. Nearly every caller already cloned the old `&ValueType`
    /// immediately anyway, so this mostly just moves that clone from the caller's
    /// side to here.
    fn output_type(&self, input: &OutputType) -> Option<ValueType>;
    /// Information about the parameters that can be passed to this command, which is useful for providing completions
    fn completion_data(&self) -> &[Parameter];
    fn definition(&self) -> Option<String>;
    /// The raw, unevaluated jobs that make up this command's body, if it is a literal
    /// closure/block -- None for anything else (a native builtin, a bound method). Lets
    /// a command like `match` interpret its own block argument's structure directly,
    /// instead of evaluating it as an ordinary sequence of jobs.
    fn jobs(&self) -> Option<&[Job]> {
        None
    }
    /// The scope a literal closure/block was created in, which its body runs in a child
    /// of -- None for anything else. Lets `class` evaluate its body's member expressions
    /// where the body itself was written.
    fn definition_scope(&self) -> Option<Scope> {
        None
    }
    /// This command compiled again, in a child of the scope it was created in where
    /// `$self` is `self_value` -- how a mixin's methods become methods of each class
    /// that includes it. `None` for a command that isn't compiled from source (and so
    /// can't see `$self` at all).
    fn recompile_with_self(
        &self,
        _self_value: &Value,
        _state: &GlobalState,
    ) -> Option<CrushResult<Command>> {
        None
    }
    /// Whether this command is a mixin's method, which `bind` compiles again with `$self`
    /// bound to the class of the value it binds to. Recorded on the command when the
    /// mixin compiles its methods (see `as_mixin_method`).
    fn is_mixin_method(&self) -> bool {
        false
    }
    /// This command, marked as a mixin's method (see `is_mixin_method`). `None` for a
    /// command that isn't compiled from source, and so can't be one.
    fn as_mixin_method(&self) -> Option<Command> {
        None
    }
    /// The compiled parameter list of a closure declared with a signature (`{|...| ...}`,
    /// even an empty one) -- None for a block (`{...}`) or anything that isn't a closure.
    fn signature_parameters(&self) -> Option<&[Parameter]> {
        None
    }
    /// What kind of command this is, for the `commands` builtin's own `type` column --
    /// "builtin" by default, overridden by `Closure` (a user-defined `{...}` block) and
    /// by `SimpleCommand` specifically for `$control.cmd` (every external process, however
    /// it was invoked -- a bareword like `ls` is itself rewritten into a `cmd` call, see
    /// `command_invocation.rs`'s `try_external_command`/`external_command` -- ends up
    /// running as this exact same builtin, so checking its identity here is enough to
    /// catch every external invocation without needing a separate code path).
    fn kind(&self) -> &'static str {
        "builtin"
    }
    /// A function that computes this command's real output type from the pipe's input
    /// type and its own arguments, if this command declared one via
    /// `#[signature(..., dynamic_output = some_fn)]` -- `None` for every command that
    /// didn't.
    fn dynamic_output(&self) -> Option<DynamicOutputFn> {
        None
    }
    /// Whether `dynamic_output_with` can give anything but `None`, so a caller can
    /// skip working out the receiver and arguments when it can't.
    fn has_dynamic_output(&self) -> bool {
        self.dynamic_output().is_some()
    }
    /// This command's real output type for this invocation, if it computes one: by
    /// default through `dynamic_output`, and for a native command by asking its helper,
    /// as far as `access` allows. `None` means the static `output_type` applies.
    fn dynamic_output_with(
        &self,
        _access: &HelperAccess,
        receiver: Option<ArgumentValue>,
        pipe_input: PipeInputType,
        arguments: &[ValidationArgument],
    ) -> Option<CrushResult<OutputType>> {
        self.dynamic_output().map(|f| f(receiver, pipe_input, arguments))
    }
    /// Candidate values for the word being completed, computed by the command itself:
    /// for a native command, by asking its helper. `parameter` is the parameter being
    /// completed, if known; `prefix` is the partial word; `arguments` are the
    /// arguments before it. `Some` replaces the parameter's `allowed` values and file
    /// name candidates for this word, even when empty; `None` means "no opinion".
    fn custom_completions(
        &self,
        _parameter: Option<&str>,
        _prefix: &str,
        _arguments: &[ValidationArgument],
    ) -> Option<Vec<Candidate>> {
        None
    }
    /// A function that completes this command's own invocation as a whole, if it
    /// declared one via `#[signature(..., complete = some_fn)]` -- `None` for every
    /// command that didn't (the overwhelming majority, which rely on the existing
    /// per-argument `Parameter.complete` instead, if anything at all).
    fn complete(&self) -> Option<CommandCompletionFn> {
        None
    }
}

struct SimpleCommand {
    call: fn(context: CommandContext) -> CrushResult<()>,
    can_block: bool,
    needs_scope: bool,
    full_name: AnySequence<AnyStr>,
    signature: AnyStr,
    short_help: AnyStr,
    long_help: Option<AnyStr>,
    output: OutputType,
    completion_data: AnySequence<Parameter>,
    dynamic_output: Option<DynamicOutputFn>,
    complete: Option<CommandCompletionFn>,
}

/**
A command that can block iff any of its arguments can block, e.g. `and` or `or`.
*/
struct ConditionCommand {
    call: fn(context: CommandContext) -> CrushResult<()>,
    full_name: AnySequence<AnyStr>,
    signature: &'static str,
    short_help: &'static str,
    long_help: Option<&'static str>,
    completion_data: AnySequence<Parameter>,
}

impl dyn CrushCommand {
    pub fn closure_command(
        name: Option<Source>,
        signature: Arc<[ParameterDefinition]>,
        job_definitions: Arc<[Job]>,
        env: &Scope,
        state: &GlobalState,
        source: Source,
    ) -> CrushResult<Command> {
        Ok(Arc::from(Closure::command(
            name,
            signature,
            job_definitions,
            env,
            state,
            source,
        )?))
    }

    pub fn closure_block(job_definitions: Arc<[Job]>, env: &Scope, source: Source) -> Command {
        Arc::from(Closure::block(job_definitions, env, source))
    }

    /// Builds a `Command` wrapping a `NativeCommand` -- the `CrushCommand` for an
    /// external executable discovered as a `.exec`/`.signature` pair. `signature` is the
    /// already-parsed `.signature` file content (`parse_signature`); `exec_path` is the
    /// `.exec` file's own path. `path` is the dotted namespace path this command will
    /// actually be reachable under -- see `NativeCommand::native_command`'s own doc
    /// comment for why that needs to be passed in here rather than inferred later.
    pub fn native_command(
        name: AnyStr,
        signature: NativeSignature,
        exec_path: PathBuf,
        path: Vec<String>,
        helper: Option<crate::lang::helper::HelperSpec>,
    ) -> Command {
        Arc::from(NativeCommand::native_command(name, signature, exec_path, path, helper))
    }

    /// `closure_command`'s side-effect-free sibling: resolves `signature`'s own
    /// type/default expressions via `ValueDefinition::eval_pure` instead of running
    /// them against a real `GlobalState`, so a caller with no `GlobalState` to give it
    /// -- the static validation pass -- can still resolve a closure literal declared
    /// with an explicit signature, not just the parameterless-block shape
    /// `closure_block` already covers. `None`, not an error, the moment any one of
    /// those expressions isn't provably pure (see `ValueDefinition::eval_pure`'s own
    /// doc comment) -- the caller falls back to treating the closure as statically
    /// unresolvable, same as before this existed.
    pub fn closure_command_pure(
        name: Option<Source>,
        signature: Arc<[ParameterDefinition]>,
        job_definitions: Arc<[Job]>,
        env: &Scope,
        source: Source,
    ) -> Option<Command> {
        Some(Arc::from(Closure::command_pure(
            name,
            signature,
            job_definitions,
            env,
            source,
        )?))
    }

    pub fn command(
        call: fn(context: CommandContext) -> CrushResult<()>,
        can_block: bool,
        needs_scope: bool,
        full_name: impl Into<AnySequence<AnyStr>>,
        signature: impl Into<AnyStr>,
        short_help: impl Into<AnyStr>,
        long_help: Option<impl Into<AnyStr>>,
        output: OutputType,
        completion_data: impl Into<AnySequence<Parameter>>,
        dynamic_output: Option<DynamicOutputFn>,
        complete: Option<CommandCompletionFn>,
    ) -> Command {
        Arc::from(SimpleCommand {
            call,
            can_block,
            needs_scope,
            full_name: full_name.into(),
            signature: signature.into(),
            short_help: short_help.into(),
            long_help: long_help.map(|h| h.into()),
            output,
            completion_data: completion_data.into(),
            dynamic_output,
            complete,
        })
    }

    pub fn condition(
        call: fn(context: CommandContext) -> CrushResult<()>,
        full_name: impl Into<AnySequence<AnyStr>>,
        signature: &'static str,
        short_help: &'static str,
        long_help: Option<&'static str>,
        completion_data: impl Into<AnySequence<Parameter>>,
    ) -> Command {
        Arc::from(ConditionCommand {
            call,
            full_name: full_name.into(),
            signature,
            short_help,
            long_help,
            completion_data: completion_data.into(),
        })
    }

    pub fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<Command> {
        // Memoized by element id like every other composite element, so a chain of
        // bound commands referenced from many places is only rebuilt once.
        if let Some(c) = state.commands.get(&id) {
            return Ok(c.clone());
        }
        // Not itself depth-guarded (reached through `Value::deserialize`, which is);
        // only a bound command's own `command` link, which recurses directly, is.
        let command = match element_at(id, elements)? {
            element::Element::Command(strings_idx) => {
                let strings: Vec<String> = Vec::deserialize(*strings_idx as usize, elements, state)?;
                let path: Vec<AnyStr> = strings.into_iter().map(AnyStr::from).collect();

                let val = state.env.get_absolute_path(path)?;
                match val {
                    Value::Command(c) => Ok(c),
                    _ => error("Expected a command"),
                }
            }
            element::Element::BoundCommand(bound_command) => {
                let this = Value::deserialize(bound_command.this as usize, elements, state)?;
                let command = state.nested(|state| {
                    <dyn CrushCommand>::deserialize(bound_command.command as usize, elements, state)
                })?;
                Ok(command.bind(this))
            }
            element::Element::Closure(_) => Closure::deserialize(id, elements, state),
            _ => error("Expected a command"),
        }?;
        state.commands.insert(id, command.clone());
        Ok(command)
    }
}

impl Display for SimpleCommand {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name())
    }
}

struct Foo<'a> {
    path: &'a AnySequence<AnyStr>,
}

impl Into<String> for Foo<'_> {
    fn into(self) -> String {
        self.path.join(".")
    }
}

/// Shared by `SimpleCommand::eval` and `ConditionCommand::eval`, which otherwise differ
/// only in which struct's `call`/`full_name` fields they read -- runs `call`, then
/// attaches `full_name` (via `Foo`) and `context`'s own source as the error's command/
/// source fallback, exactly the same way for both.
fn eval_traced(
    call: fn(context: CommandContext) -> CrushResult<()>,
    full_name: &AnySequence<AnyStr>,
    context: CommandContext,
) -> CrushResult<()> {
    let source = context.source.clone();
    call(context)
        .with_command(Foo { path: full_name })
        .with_source_fallback(&source)
}

/// Shared by `SimpleCommand::serialize` and `ConditionCommand::serialize`: both turn
/// `full_name` into a `Vec<String>`, serialize that, and push an
/// `element::Element::Command` referencing it -- the only thing that ever differed
/// between them was which struct's `full_name` field was read.
fn serialize_named_command(
    full_name: &AnySequence<AnyStr>,
    elements: &mut Vec<Element>,
    state: &mut SerializationState,
) -> CrushResult<usize> {
    let strings: Vec<String> = full_name.iter().map(|s| s.to_string()).collect();
    let strings_idx = strings.serialize(elements, state)?;
    let idx = elements.len();
    elements.push(Element {
        element: Some(element::Element::Command(strings_idx as u64)),
    });
    Ok(idx)
}

/// Shared by every command kind's own `Help::long_help()` (`SimpleCommand`/
/// `ConditionCommand`/`NativeCommand`): each builds its own list of optional sections
/// (a description, an "## Input signature", an "## Output signature", ...), then
/// flattens and joins whichever ones are actually present with a blank line between
/// them -- or reports no long help at all if none were. `pub(crate)` so `native.rs`,
/// a sibling module, can reuse it too.
pub(crate) fn join_help_sections(sections: impl IntoIterator<Item = Option<String>>) -> Option<String> {
    let sections: Vec<String> = sections.into_iter().flatten().collect();
    if sections.is_empty() {
        None
    } else {
        Some(sections.join("\n\n"))
    }
}

impl CrushCommand for SimpleCommand {
    fn eval(&self, context: CommandContext) -> CrushResult<()> {
        eval_traced(self.call, &self.full_name, context)
    }

    fn needs_scope(&self) -> bool {
        self.needs_scope
    }

    fn might_block(&self, _arg: &[ArgumentDefinition]) -> bool {
        self.can_block
    }

    fn name(&self) -> AnyStr {
        self.full_name[self.full_name.len() - 1].clone()
    }

    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize> {
        serialize_named_command(&self.full_name, elements, state)
    }

    fn output_type(&self, input: &OutputType) -> Option<ValueType> {
        self.output.calculate(input).cloned()
    }

    fn completion_data(&self) -> &[Parameter] {
        &self.completion_data
    }

    fn definition(&self) -> Option<String> {
        None
    }

    fn kind(&self) -> &'static str {
        if self.full_name.iter().map(|s| s.as_ref()).eq(["global", "control", "cmd"]) {
            "external"
        } else {
            "builtin"
        }
    }

    fn dynamic_output(&self) -> Option<DynamicOutputFn> {
        self.dynamic_output
    }

    fn complete(&self) -> Option<CommandCompletionFn> {
        self.complete
    }
}

impl Help for SimpleCommand {
    fn signature(&self) -> String {
        self.signature.to_string()
    }

    fn short_help(&self) -> String {
        self.short_help.to_string()
    }

    fn long_help(&self) -> Option<String> {
        join_help_sections([
            self.long_help.as_ref().map(|s| s.to_string()),
            input_signature_section(&self.completion_data),
            self.output.format(),
        ])
    }
}

impl std::cmp::PartialEq for SimpleCommand {
    fn eq(&self, _other: &SimpleCommand) -> bool {
        false
    }
}

impl Eq for SimpleCommand {}

impl std::fmt::Debug for SimpleCommand {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "Command")
    }
}

impl Display for ConditionCommand {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name())
    }
}

impl CrushCommand for ConditionCommand {
    fn eval(&self, context: CommandContext) -> CrushResult<()> {
        eval_traced(self.call, &self.full_name, context)
    }

    fn name(&self) -> AnyStr {
        AnyStr::Borrowed("conditional command")
    }

    fn might_block(&self, arguments: &[ArgumentDefinition]) -> bool {
        arguments.iter().any(|arg| arg.value.can_block())
    }

    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize> {
        serialize_named_command(&self.full_name, elements, state)
    }

    fn output_type(&self, _input: &OutputType) -> Option<ValueType> {
        None
    }

    fn completion_data(&self) -> &[Parameter] {
        &self.completion_data
    }

    fn definition(&self) -> Option<String> {
        None
    }
}

impl Help for ConditionCommand {
    fn signature(&self) -> String {
        self.signature.to_string()
    }

    fn short_help(&self) -> String {
        self.short_help.to_string()
    }

    fn long_help(&self) -> Option<String> {
        join_help_sections([
            self.long_help.map(|s| s.to_string()),
            input_signature_section(&self.completion_data),
        ])
    }
}

impl PartialEq for ConditionCommand {
    fn eq(&self, _other: &ConditionCommand) -> bool {
        false
    }
}

impl Eq for ConditionCommand {}

#[derive(Clone)]
pub struct Parameter {
    pub name: AnyStr,
    pub value_type: ValueType,
    pub default: Option<Value>,
    pub allowed: Option<Vec<Value>>,
    pub description: Option<AnyStr>,
    pub complete: Option<
        fn(
            cmd: &PartialCommandResult,
            cursor: usize,
            scope: &Scope,
            res: &mut Vec<Completion>,
        ) -> CrushResult<()>,
    >,
    pub named: bool,
    pub unnamed: bool,
    /// If true, tab completion for this parameter only offers directories, never plain
    /// files -- set via `#[directories_only]` in a `#[signature(...)]` struct. This is
    /// a completion-time hint only; it doesn't restrict what value the parameter
    /// actually accepts at runtime, the same way `#[values(...)]` guides completion
    /// without validating against it.
    pub dirs_only: bool,
    /// If true, tab completion offers file names for this parameter, since a path is a
    /// plain string and its type can't say so. Set by the `#[signature(...)]` macro for a
    /// `PathBuf`/`Files` field, a `#[directories_only]` or `#[executable]` one, and a
    /// `Text` marked `#[file_completion]`; any other argument only gets file names once
    /// the user starts typing a path (`./x`). Like `dirs_only`, a completion-time hint
    /// only.
    pub file_completion: bool,
    /// If true, this parameter names a program to run (`cmd`'s `command`), which is
    /// looked up on `$PATH` unless it has a `/` in it: tab completion writes a file in
    /// the current directory as `./name`, so that it names that file. Set via
    /// `#[executable]` in a `#[signature(...)]` struct, which implies
    /// `file_completion`. A completion-time hint only.
    pub executable: bool,
    /// Whether a closure parameter's type was written in its source (`|$v: $any|`), as
    /// opposed to left out (`|$v|`, whose `value_type` is `Any` too). It only tells the
    /// two `Any`s apart: a parameter whose type isn't `Any` is typed either way. Binding
    /// declares an annotated parameter with its annotation as its declared type, and an
    /// unannotated one with its value's type (`bind_parameter` in `closure.rs`), and
    /// `Display` shows an annotated `$any`. Every other command's parameters set it
    /// `false`, so their `$any`s are shown as before: without a type.
    pub annotated: bool,
}

fn fmt_value_type_annotation(value_type: &ValueType, annotated: bool, f: &mut Formatter<'_>) -> std::fmt::Result {
    if annotated || *value_type != ValueType::Any {
        if value_type.is_parametrized() {
            f.write_str(": $(")?;
            value_type.fmt(f)?;
            f.write_str(")")?;
        } else {
            f.write_str(": $")?;
            value_type.fmt(f)?;
        }
    }
    Ok(())
}

impl Display for Parameter {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match (self.named, self.unnamed) {
            (false, false) => {
                f.write_str("$")?;
                self.name.fmt(f)?;
                fmt_value_type_annotation(&self.value_type, self.annotated, f)?;
                if let Some(default) = &self.default {
                    // `repr` first, `Display` only for a value with no literal:
                    // the two disagree exactly for the types whose real literal
                    // syntax isn't just the bare number/word `Display` shows -- a
                    // `duration`'s own `Display` (`duration_format`, a
                    // human-readable, clock-style rendering, "1" for one second)
                    // isn't something a caller could actually type back as this
                    // parameter's default; its `Repr` ("1s") is.
                    f.write_str(" = ")?;
                    f.write_str(&default.repr_or_display())?;
                }
                Ok(())
            }
            (true, false) => {
                f.write_str("@@ $")?;
                self.name.fmt(f)?;
                fmt_value_type_annotation(&self.value_type, self.annotated, f)?;
                Ok(())
            }
            (false, true) => {
                f.write_str("@ $")?;
                self.name.fmt(f)?;
                fmt_value_type_annotation(&self.value_type, self.annotated, f)?;
                Ok(())
            }
            (true, true) => Ok(()), // This is an error, but per the API docs, formatting should be considered an infallible operation, so we do nothing.
        }
    }
}

/// One `Parameter` rendered as a markdown bullet -- shared by every command
/// kind's own `Help::long_help()` (`SimpleCommand`/`ConditionCommand`, whose
/// `#[signature(...)]`-generated `completion_data` is a real `Vec<Parameter>`
/// just like a native command's own parsed `.signature`), so there's exactly
/// one place that decides what a parameter's own bullet looks like. This
/// used to be two separate implementations: the macro built its own copy of
/// this text *at compile time*, by pattern-matching the literal Rust source
/// tokens of a `#[default(...)]` attribute (e.g. recognizing the text
/// `"Duration::seconds(1)"` and hand-converting it to `"1s"`) -- which drifts
/// the moment a default is anything that pattern doesn't anticipate (a
/// `Duration::minutes(1)`, say), and never backtick-quoted the value at all.
/// A real, already-parsed `Parameter`'s own `default`/`allowed` are real
/// `Value`s, so there's no need to approximate from source text at all.
fn parameter_bullet(p: &Parameter) -> String {
    let type_name = p
        .value_type
        .simple_name()
        .map(|s| s.to_string())
        .unwrap_or_else(|| p.value_type.to_string());
    // `.repr_or_display()`, not `Display`/`to_string()`: a default/allowed
    // value shown here is meant to look like something the caller could
    // actually type back (e.g. a `duration`'s own literal syntax, "1s", not
    // its human-readable `Display`, "1"), when it has a literal at all. Backtick-quoted so it renders as a
    // value in markdown, matching how `bullet_name`/every other value shown
    // in this same bullet already does.
    let allowed_markdown =
        |allowed: &[Value]| allowed.iter().map(|v| format!("`{}`", v.repr_or_display())).collect::<Vec<_>>().join(", ");
    let type_and_default = match (&p.default, &p.allowed) {
        (Some(d), Some(a)) => format!(" (default: `{}`, allowed: {})", d.repr_or_display(), allowed_markdown(a)),
        (Some(d), None) => format!(" (default: `{}`)", d.repr_or_display()),
        (None, Some(a)) => format!(" ({}, allowed: {})", type_name, allowed_markdown(a)),
        (None, None) => format!(" ({})", type_name),
    };
    let description = p.description.as_deref().unwrap_or("");
    format!("* `{}`{} {}", p.name, type_and_default, description)
}

/// The "## Input signature" section itself -- `None` unless at least one of
/// `parameters` has a description, matching the old macro-generated
/// behavior exactly (a command with no described parameters at all, like
/// `$host.procs` or `and`/`or`, simply has no input signature to show).
pub(crate) fn input_signature_section(parameters: &[Parameter]) -> Option<String> {
    let bullets: Vec<String> = parameters.iter().filter(|p| p.description.is_some()).map(parameter_bullet).collect();
    if bullets.is_empty() {
        return None;
    }
    Some(format!(
        "## Input signature\n\nThis command accepts the following arguments:\n\n{}",
        bullets.join("\n")
    ))
}

/// A parameter as written. A type is `None` when the parameter has no annotation
/// (`|$v|`), which isn't the same as an annotation of `$any` (`|$v: $any|`): see
/// `Parameter::annotated`.
#[derive(Clone)]
pub enum ParameterDefinition {
    Normal(
        TrackedString,
        Option<ValueDefinition>,
        Option<ValueDefinition>,
        Option<TrackedString>,
    ),
    Named {
        name: TrackedString,
        value_type: Option<ValueDefinition>,
        description: Option<TrackedString>,
    },
    Unnamed {
        name: TrackedString,
        value_type: Option<ValueDefinition>,
        description: Option<TrackedString>,
    },
    Meta(TrackedString, TrackedString),
}

/// The parameter as code. A parameter with documentation (or a meta entry, like a short
/// help) has none: this doesn't write documentation back out.
impl Repr for ParameterDefinition {
    fn repr(&self) -> CrushResult<String> {
        let undocumented = || data_error("A documented parameter has no literal representation");
        match self {
            ParameterDefinition::Normal(_, _, _, Some(_))
            | ParameterDefinition::Named { description: Some(_), .. }
            | ParameterDefinition::Unnamed { description: Some(_), .. }
            | ParameterDefinition::Meta(_, _) => undocumented(),
            ParameterDefinition::Normal(name, value_type, default, None) => Ok(format!(
                "${}{}{}",
                name.string,
                annotation_repr(value_type)?,
                match default {
                    Some(default) => format!(" = {}", default.repr()?),
                    None => String::new(),
                }
            )),
            ParameterDefinition::Named { name, value_type, .. } => {
                Ok(format!("@@ ${}{}", name.string, annotation_repr(value_type)?))
            }
            ParameterDefinition::Unnamed { name, value_type, .. } => {
                Ok(format!("@ ${}{}", name.string, annotation_repr(value_type)?))
            }
        }
    }
}

/// A parameter's annotation as code, with its leading `: `, or nothing if it has none.
fn annotation_repr(value_type: &Option<ValueDefinition>) -> CrushResult<String> {
    Ok(match value_type {
        Some(value_type) => format!(": {}", value_type.repr()?),
        None => String::new(),
    })
}

/// A parameter's annotation, with its leading `: $`, or nothing if it has none.
fn fmt_annotation(value_type: &Option<ValueDefinition>, f: &mut Formatter<'_>) -> std::fmt::Result {
    if let Some(value_type) = value_type {
        f.write_str(": $")?;
        value_type.fmt(f)?;
    }
    Ok(())
}

impl Display for ParameterDefinition {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            ParameterDefinition::Normal(name, value_type, default, _doc) => {
                f.write_str("$")?;
                name.fmt(f)?;
                fmt_annotation(value_type, f)?;
                if let Some(default) = default {
                    f.write_str(" = ")?;
                    default.fmt(f)?;
                }
                Ok(())
            }
            ParameterDefinition::Named { name, value_type, .. } => {
                f.write_str("@@ $")?;
                name.fmt(f)?;
                fmt_annotation(value_type, f)?;
                Ok(())
            }
            ParameterDefinition::Unnamed { name, value_type, .. } => {
                f.write_str("@ $")?;
                name.fmt(f)?;
                fmt_annotation(value_type, f)?;
                Ok(())
            }
            ParameterDefinition::Meta(_key, _value) => Ok(()),
        }
    }
}
