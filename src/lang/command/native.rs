//! `NativeCommand`: the `CrushCommand` implementation for an external executable
//! discovered as a `.exec`/`.signature` pair (see
//! `docs/superpowers/plans/2026-11-22-native-commands-plan.md`). Argument binding is
//! shared with `Closure` via `bind_arguments` (`closure.rs`) rather than duplicated
//! here -- this module only adds what `Closure` doesn't need: packing the bound values
//! into a single `Value::Struct`, suitable for eventually (from a later task on) being
//! shipped across the wire to the child process as its own argument frame.
//!
//! `eval` is intentionally stubbed in this task: it binds arguments for real, so a bad
//! call still fails with a real argument-binding error, but always fails afterward with
//! a fixed "not yet implemented" error rather than spawning anything. A later task
//! replaces that one line once there's a real child process to talk to.

use crate::lang::any_str::AnyStr;
use crate::lang::argument::{Argument, ArgumentDefinition};
use crate::lang::ast::source::Source;
use crate::lang::command::closure::bind_arguments;
use crate::lang::command::{
    BoundCommand, Command, CrushCommand, NativeSignature, OutputType, Parameter,
};
use crate::lang::data::r#struct::Struct;
use crate::lang::errors::{CrushResult, error, serialization_error};
use crate::lang::help::Help;
use crate::lang::serialization::SerializationState;
use crate::lang::serialization::model::Element;
use crate::lang::state::contexts::{CommandContext, EvalContext};
use crate::lang::state::global_state::GlobalState;
use crate::lang::state::scope::{Scope, ScopeType};
use crate::lang::value::{Value, ValueType};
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

/// A `CrushCommand` backed by an external executable, found as a `.exec`/`.signature`
/// pair. Its metadata (`signature_data`/`signature_string`/`short_help`/`long_help`/
/// `output`) all come straight from the parsed `.signature` file (`NativeSignature`);
/// `exec_path` is the `.exec` file itself, not yet used by anything in this task.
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
        let long_help = signature.long_help.join("\n\n");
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
    fn eval(&self, context: CommandContext) -> CrushResult<()> {
        bind_native_arguments(
            &self.signature_data,
            &self.name,
            &context.source,
            context.arguments,
            &context.scope,
            &context.global_state,
        )?;
        error("native command execution not yet implemented")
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
