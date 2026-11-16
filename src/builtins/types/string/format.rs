use crate::builtins::types::OrderedStringMap;
use crate::builtins::types::string::format::FormatState::*;
use crate::lang::command::OutputType::Known;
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

fn format_argument(res: &mut String, arg: Option<&Argument>) -> CrushResult<()> {
    res.push_str(arg.ok_or("Missing argument")?.value.to_string().as_str());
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
                    format_argument(&mut res, param.get(implicit_idx))?;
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
                    format_argument(&mut res, param.get(idx))?;
                    Normal
                }
                // Checked, not plain `idx * 10 + digit`: an absurdly long run of
                // digits (e.g. a pasted/generated format string, not necessarily
                // hostile) overflows a bare `usize` multiply/add, which panics and
                // kills the calling thread instead of just rejecting the format
                // string -- the same failure mode as the two below.
                '0'..='9' => {
                    let digit = ch.to_digit(10).unwrap() as usize;
                    match idx.checked_mul(10).and_then(|v| v.checked_add(digit)) {
                        Some(next) => Index(next),
                        None => return command_error("Format string argument index too large."),
                    }
                }
                _ => return command_error("Invalid format string"),
            },

            Name(mut name) => match ch {
                '}' => {
                    format_argument(&mut res, argument_by_name(name.as_str(), &param))?;
                    Normal
                }
                _ => {
                    name.push(ch);
                    Name(name)
                },
            },
        }
    }
    Ok(res)
}

#[signature(
    types.string.format,
    can_block = false,
    output = Known(ValueType::String),
    short = "Format arguments into a string.",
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
