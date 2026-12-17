//! Methods of commands: `bind`.

use crate::lang::any_str::AnyStr;
use crate::lang::command::OutputType::Known;
use crate::lang::command::{Command, CommandBinder};
use crate::lang::data::r#struct::StructKind;
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::state::contexts::CommandContext;
use crate::lang::value::{Value, ValueType};
use ordered_map::OrderedMap;
use signature::signature;
use std::sync::OnceLock;

pub fn methods() -> &'static OrderedMap<AnyStr, Command> {
    static CELL: OnceLock<OrderedMap<AnyStr, Command>> = OnceLock::new();
    CELL.get_or_init(|| {
        let mut res: OrderedMap<AnyStr, Command> = OrderedMap::new();
        Bind::declare_method(&mut res);
        res
    })
}

#[signature(
    types.command.bind,
    can_block = false,
    output = Known(ValueType::Command),
    short = "Return this command with `$this` bound to the specified value.",
    long = "If this command is a method defined in a mixin and the value is an instance of a class, it is first compiled again with `$self` bound to that class; any other command keeps its own `$self`. This is how a class method that overrides a mixin's method calls the mixin's version: `$($ordered.max.bind $this) $other`.",
    long = "",
    long = "Also useful to pass a method around as a callback, bound to the value it should be called on.",
    example = "$greeter := $(class {|$name: $string| greet {|| \"hello, {}\".format $this.name}})",
    example = "$greet := $($greeter.greet.bind $($greeter.new \"world\"))",
    example = "$greet",
)]
struct Bind {
    #[description("the value to bind `$this` to.")]
    this: Value,
}

fn bind(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Bind = Bind::parse(context.remove_arguments(), &context.global_state.printer())?;
    let command = match context.this.take() {
        Some(Value::Command(command)) => command,
        _ => return command_error("`bind`: expected a command to bind."),
    };
    // Only a mixin's own method is compiled again for the host: any other command keeps
    // the `$self` it was compiled with.
    let command = match (&cfg.this, command.defining_self()) {
        (Value::Struct(instance), Some(Value::Struct(defined_in)))
            if matches!(defined_in.kind(), StructKind::Mixin { .. }) =>
        {
            match instance.class() {
                Some(class) => match command.recompile_with_self(&Value::Struct(class), &context.global_state) {
                    Some(recompiled) => recompiled?,
                    None => command,
                },
                None => command,
            }
        }
        _ => command,
    };
    context.output.send(Value::Command(command.bind(cfg.this)))
}
