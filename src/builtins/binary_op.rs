use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::errors::CrushResult;
use crate::lang::value::{Value, ValueType};

/// Resolves one `DurationOrTime`-typed argument's real type (`Duration` or `Time`), by
/// name or by its position among unnamed arguments -- shared by `duration.__add__`'s and
/// `time.__sub__`'s own `dynamic_output`, mirroring `math::number_argument_type`'s own
/// shape for `Number`. `Ok(None)` means the argument wasn't given at all, or its value
/// isn't resolved yet; only a literal of some other type entirely is a real error.
pub fn duration_or_time_argument_type(
    arguments: &[ValidationArgument],
    field_name: &str,
    positional_index: usize,
) -> CrushResult<Option<ValueType>> {
    let mut seen = 0usize;
    for arg in arguments {
        let is_this_one = match &arg.argument_type {
            Some(name) => name == field_name,
            None => {
                let matched = seen == positional_index;
                seen += 1;
                matched
            }
        };
        if !is_this_one {
            continue;
        }
        return match &arg.value {
            ArgumentValue::Value(Value::Duration(_)) => Ok(Some(ValueType::Duration)),
            ArgumentValue::Value(Value::Time(_)) => Ok(Some(ValueType::Time)),
            ArgumentValue::Type(t @ (ValueType::Duration | ValueType::Time)) => {
                Ok(Some(t.clone()))
            }
            ArgumentValue::Unknown | ArgumentValue::Type(_) => Ok(None),
            _ => arg.error(format!("`{}` must be a duration or a time", field_name)),
        };
    }
    Ok(None)
}

macro_rules! binary_op {
    ($name:ident, $this_type:ident, $($input_type:ident, $output_type:ident, $operation:expr), *) => {
fn $name(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(1)?;
    let this = context.this.$this_type()?;
    match (context.arguments.value(0)?) {
        $( Value::$input_type(v) => context.output.send(Value::$output_type($operation(this, v))), )*
        other => return crate::lang::errors::command_error(format!(
            "Incompatible argument type `{}` for arithmetic operation.",
            other.value_type().brief().to_string(),
            )),
    }
}
    }
}
