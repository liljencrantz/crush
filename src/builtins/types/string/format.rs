use std::fmt::Display;
use crate::builtins::types::OrderedStringMap;
use crate::builtins::types::string::format::FormatState::*;
use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::command::OutputType::Known;
use crate::lang::command::{OutputType, PipeInputType};
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::this::This;
use crate::lang::value::ValueType;
use crate::lang::{argument::Argument, value::Value};
use signature::signature;

enum FormatState {
    Normal,
    OpenBrace,
    CloseBrace,
    Index(usize),
    Name(String),
}

fn format_argument(res: &mut String, key: impl Display, arg: Option<&Argument>) -> CrushResult<()> {
    res.push_str(arg.ok_or_else(|| format!("Missing argument `{}`", key.to_string()))?.value.to_string().as_str());
    Ok(())
}

fn argument_by_name<'a>(name: &str, param: &'a [Argument]) -> Option<&'a Argument> {
    for a in param {
        if let Some(arg_name) = a.argument_type.as_deref() {
            if name == arg_name {
                return Some(a);
            }
        }
    }
    None
}

fn do_format(format: &str, param: Vec<Argument>) -> CrushResult<String> {
    let mut implicit_idx = 0;
    let mut res = String::new();
    let mut state = Normal;
    for ch in format.chars() {
        state = match state {
            Normal => match ch {
                '{' => OpenBrace,
                '}' => CloseBrace,
                _ => {
                    res.push(ch);
                    Normal
                }
            },

            CloseBrace => match ch {
                '}' => {
                    res.push('}');
                    Normal
                }
                _ => return command_error("Unmatched closing brace."),
            },

            OpenBrace => match ch {
                '{' => {
                    res.push('{');
                    Normal
                }
                '}' => {
                    format_argument(&mut res, &implicit_idx, param.get(implicit_idx))?;
                    implicit_idx += 1;
                    Normal
                }
                '0'..='9' => Index(ch.to_digit(10).unwrap() as usize),
                'a'..='z' | 'A'..='Z' => {
                    let mut res = String::with_capacity(10);
                    res.push(ch);
                    Name(res)
                },
                _ => return command_error("Invalid format string."),
            },

            Index(idx) => match ch {
                '}' => {
                    format_argument(&mut res, &idx, param.get(idx))?;
                    Normal
                }
                '0'..='9' => {
                    let digit = ch.to_digit(10).unwrap() as usize;
                    match idx.checked_mul(10).and_then(|v| v.checked_add(digit)) {
                        Some(next) => Index(next),
                        None => return command_error("Format string argument index too large."),
                    }
                }
                ch => return command_error(format!("Invalid format string `{}{}`", idx, ch)),
            },

            Name(mut name) => match ch {
                '}' => {
                    format_argument(&mut res, name.as_str(), argument_by_name(name.as_str(), &param))?;
                    Normal
                }
                _ => {
                    name.push(ch);
                    Name(name)
                },
            },
        }
    }
    match state {
        Normal => Ok(res),
        CloseBrace => command_error("Unmatched closing brace."),
        OpenBrace => command_error("Unmatched open brace."),
        Index(_) | Name(_)=> command_error("Missing closing brace"),
    }
}

/// `argument_by_name` for a `ValidationArgument` slice -- same name-lookup logic as the
/// real, runtime `argument_by_name` above, since `ValidationArgument` shares the same
/// `argument_type: Option<String>` shape `Argument` does.
fn validation_argument_by_name<'a>(
    name: &str,
    param: &'a [ValidationArgument],
) -> Option<&'a ValidationArgument> {
    for a in param {
        if let Some(arg_name) = a.argument_type.as_deref() {
            if name == arg_name {
                return Some(a);
            }
        }
    }
    None
}

/// Checks that a placeholder referencing `key` (an implicit/explicit index, or a name)
/// actually has a corresponding argument -- the validation-time counterpart of
/// `format_argument`, which doesn't need the argument's real *value* (nothing is
/// actually formatted here), just its presence.
fn check_format_argument(key: impl Display, arg: Option<&ValidationArgument>) -> CrushResult<()> {
    if arg.is_none() {
        return command_error(format!("Missing argument `{}`", key));
    }
    Ok(())
}

/// Validates `format` against `param` at validation time, before anything runs --
/// mirrors `do_format`'s own state machine exactly (same placeholder syntax, same
/// implicit/explicit-index and named-placeholder rules), but only checks that the
/// format string is well-formed and that every placeholder it references has a
/// corresponding argument; it never needs an argument's real value, since nothing is
/// actually formatted. Used by `format_dynamic_output`, which only runs this when the
/// format string itself (`this`) is statically known -- a non-literal receiver (a
/// variable, a substitution) is left entirely unchecked, never flagged, per this
/// project's own validation-pass convention.
fn check_format_string(format: &str, param: &[ValidationArgument]) -> CrushResult<()> {
    let mut implicit_idx = 0;
    let mut state = Normal;
    for ch in format.chars() {
        state = match state {
            Normal => match ch {
                '{' => OpenBrace,
                '}' => CloseBrace,
                _ => Normal,
            },

            CloseBrace => match ch {
                '}' => Normal,
                _ => return command_error("Unmatched closing brace."),
            },

            OpenBrace => match ch {
                '{' => Normal,
                '}' => {
                    check_format_argument(implicit_idx, param.get(implicit_idx))?;
                    implicit_idx += 1;
                    Normal
                }
                '0'..='9' => Index(ch.to_digit(10).unwrap() as usize),
                'a'..='z' | 'A'..='Z' => {
                    let mut res = String::with_capacity(10);
                    res.push(ch);
                    Name(res)
                }
                _ => return command_error("Invalid format string."),
            },

            Index(idx) => match ch {
                '}' => {
                    check_format_argument(idx, param.get(idx))?;
                    Normal
                }
                '0'..='9' => {
                    let digit = ch.to_digit(10).unwrap() as usize;
                    match idx.checked_mul(10).and_then(|v| v.checked_add(digit)) {
                        Some(next) => Index(next),
                        None => return command_error("Format string argument index too large."),
                    }
                }
                ch => return command_error(format!("Invalid format string `{}{}`", idx, ch)),
            },

            Name(mut name) => match ch {
                '}' => {
                    check_format_argument(
                        name.as_str(),
                        validation_argument_by_name(name.as_str(), param),
                    )?;
                    Normal
                }
                _ => {
                    name.push(ch);
                    Name(name)
                }
            },
        }
    }
    match state {
        Normal => Ok(()),
        CloseBrace => command_error("Unmatched closing brace."),
        OpenBrace => command_error("Unmatched open brace."),
        Index(_) | Name(_) => command_error("Missing closing brace"),
    }
}

/// `string.format`'s own `dynamic_output`: the output type is always `String`
/// regardless of the format string's own content, so this exists purely to run
/// `check_format_string` as a side effect -- it only does so when the receiver (the
/// format string itself) is a statically-known literal; anything else (a variable, a
/// substitution) has no checkable format string at validation time, so it's left
/// unchecked, never flagged, same as everywhere else in this pass.
fn format_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    if let Some(ArgumentValue::Value(Value::String(format))) = receiver {
        check_format_string(&format, arguments)?;
    }
    Ok(Known(ValueType::String))
}

#[signature(
    types.string.format,
    can_block = false,
    output = Known(ValueType::String),
    dynamic_output = format_dynamic_output,
    short = "Format arguments into a string.",
    example = "$name := \"World\"",
    example = "\"Hello {name}\".format name=$name")]
#[allow(unused)]
pub struct Format {
    #[description("the named parameters to format into the pattern string.")]
    #[named()]
    named: OrderedStringMap<Value>,
    #[description("the unnamed parameters to format into the pattern string.")]
    #[unnamed()]
    unnamed: Vec<Value>,
}

pub fn format(mut context: CommandContext) -> CrushResult<()> {
    let format = context.this.string()?;
    context
        .output
        .send(Value::from(do_format(&format, context.arguments)?))
}
