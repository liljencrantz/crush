//! `BoundCommand`: a command with its `$this` bound to a value -- what a member access
//! (`$p.len`) and `$cmd.bind $value` produce.

use super::{Command, CrushCommand, DynamicOutputFn, OutputType, Parameter, PipeInputType};
use crate::lang::any_str::AnyStr;
use crate::lang::argument::{ArgumentDefinition, ArgumentValue, ValidationArgument};
use crate::lang::errors::{CrushResult, CrushResultExtra};
use crate::lang::help::Help;
use crate::lang::helper::pool::HelperAccess;
use crate::lang::helper::protocol::Candidate;
use crate::lang::serialization::capture::Discovery;
use crate::lang::serialization::model;
use crate::lang::serialization::model::{Element, element};
use crate::lang::serialization::{Serializable, SerializationState};
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::global_state::GlobalState;
use crate::lang::value::{Value, ValueType};
use std::fmt::{Display, Formatter};
use std::sync::Arc;

pub struct BoundCommand {
    pub(super) command: Command,
    pub(super) this: Value,
}

impl Display for BoundCommand {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name())
    }
}

impl CrushCommand for BoundCommand {
    fn eval(&self, mut context: CommandContext) -> CrushResult<()> {
        context.this = Some(self.this.clone());
        let source = context.source.clone();
        self.command
            .eval(context)
            .with_command(self.name())
            .with_source_fallback(&source)
    }

    fn might_block(&self, arguments: &[ArgumentDefinition]) -> bool {
        self.command.might_block(arguments)
    }

    fn name(&self) -> AnyStr {
        self.command.name()
    }

    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize> {
        let this = self.this.serialize(elements, state)? as u64;
        let command = state.nested(|state| self.command.serialize(elements, state))? as u64;
        let idx = elements.len();
        elements.push(Element {
            element: Some(element::Element::BoundCommand(model::BoundCommand {
                this,
                command,
            })),
        });
        Ok(idx)
    }

    fn discover(&self, discovery: &mut Discovery) -> CrushResult<()> {
        discovery.push(self.this.clone());
        discovery.push(Value::Command(self.command.clone()));
        Ok(())
    }

    fn bind_helper(&self, _: &Command, this: Value) -> Command {
        Arc::from(BoundCommand {
            command: self.command.clone(),
            this: this.clone(),
        })
    }

    fn is_mixin_method(&self) -> bool {
        self.command.is_mixin_method()
    }

    fn as_mixin_method(&self) -> Option<Command> {
        self.command.as_mixin_method().map(|command| -> Command {
            Arc::new(BoundCommand {
                command,
                this: self.this.clone(),
            })
        })
    }

    /// The wrapped command recompiled, still bound to the same value.
    fn recompile_with_self(
        &self,
        self_value: &Value,
        state: &GlobalState,
    ) -> Option<CrushResult<Command>> {
        self.command
            .recompile_with_self(self_value, state)
            .map(|res| {
                res.map(|command| -> Command {
                    Arc::new(BoundCommand {
                        command,
                        this: self.this.clone(),
                    })
                })
            })
    }

    fn output_type(&self, input: &OutputType) -> Option<ValueType> {
        self.command.output_type(input)
    }

    fn completion_data(&self) -> &[Parameter] {
        self.command.completion_data()
    }

    fn definition(&self) -> Option<String> {
        self.command.definition()
    }

    fn kind(&self) -> &'static str {
        self.command.kind()
    }

    fn dynamic_output(&self) -> Option<DynamicOutputFn> {
        self.command.dynamic_output()
    }

    fn has_dynamic_output(&self) -> bool {
        self.command.has_dynamic_output()
    }

    fn dynamic_output_with(
        &self,
        access: &HelperAccess,
        receiver: Option<ArgumentValue>,
        pipe_input: PipeInputType,
        arguments: &[ValidationArgument],
    ) -> Option<CrushResult<OutputType>> {
        self.command.dynamic_output_with(access, receiver, pipe_input, arguments)
    }

    fn custom_completions(
        &self,
        parameter: Option<&str>,
        prefix: &str,
        arguments: &[ValidationArgument],
    ) -> Option<Vec<Candidate>> {
        self.command.custom_completions(parameter, prefix, arguments)
    }
}

impl Help for BoundCommand {
    fn signature(&self) -> String {
        self.command.signature()
    }

    fn short_help(&self) -> String {
        self.command.short_help()
    }

    fn long_help(&self) -> Option<String> {
        self.command.long_help()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::command::CommandBinder;
    use crate::lang::serialization::{deserialize_reader_sync, serialize_writer_sync};
    use crate::lang::state::scope::Scope;
    use std::io::Cursor;

    #[test]
    fn bound_command_round_trips_through_pup() {
        let root = Scope::create_root();
        let block = <dyn CrushCommand>::closure_block(
            Arc::from(Vec::new()),
            &root,
            crate::lang::ast::source::Source::new(
                crate::lang::ast::source::SourceType::Input,
                Arc::from(""),
            ),
        );
        let bound = block.bind(Value::Integer(42));
        let block = block.clone();
        let mut buf = Vec::new();
        serialize_writer_sync(Value::Command(bound), &mut buf).unwrap();
        let Value::Command(back) =
            deserialize_reader_sync(&mut Cursor::new(buf.clone()), &Scope::create_root()).unwrap()
        else {
            panic!("expected a command");
        };
        // Written back out, the copy is byte for byte the original: still bound, to
        // the same value.
        let mut again = Vec::new();
        serialize_writer_sync(Value::Command(back), &mut again).unwrap();
        assert_eq!(again, buf);
        let mut unbound = Vec::new();
        serialize_writer_sync(Value::Command(block), &mut unbound).unwrap();
        assert_ne!(unbound, buf);
    }
}
