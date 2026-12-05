//! Small helpers shared by `dict.rs` and `list.rs`'s own `dynamic_output` validation
//! logic -- both types check one of their own arguments' statically-known type against
//! the receiver's key/value or element type ahead of time, which needs first finding
//! the right `ValidationArgument` and then reading its type out of it.

use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::value::ValueType;

/// One `ValidationArgument`'s own statically-known type, if any.
pub fn argument_value_type(value: &ArgumentValue) -> Option<ValueType> {
    match value {
        ArgumentValue::Value(v) => Some(v.value_type()),
        ArgumentValue::Type(t) => Some(t.clone()),
        ArgumentValue::Unknown => None,
    }
}

/// Resolves one argument, by name or by its position among unnamed arguments.
pub fn find_argument<'a>(
    arguments: &'a [ValidationArgument],
    field_name: &str,
    positional_index: usize,
) -> Option<&'a ValidationArgument> {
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
        if is_this_one {
            return Some(arg);
        }
    }
    None
}
