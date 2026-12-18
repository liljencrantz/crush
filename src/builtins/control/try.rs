use crate::lang::argument::{Argument, ArgumentValue, ValidationArgument};
use crate::lang::command::OutputType::{Known, Unknown};
use crate::lang::command::{Command, OutputType, PipeInputType};
use crate::lang::errors::{CrushError, CrushResult, command_error};
use crate::lang::pipe::pipe;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::ScopeType;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use signature::signature;

/// Deduplicates `types`, then collapses to the one type directly if only one
/// distinct type survives, or wraps the rest in `ValueType::one_of` -- same shape
/// as `Closure::return_type_of`'s own dedup/collapse step.
fn union_types(types: Vec<ValueType>) -> ValueType {
    let mut deduped: Vec<ValueType> = Vec::new();
    for t in types {
        if !deduped.contains(&t) {
            deduped.push(t);
        }
    }
    match deduped.len() {
        1 => deduped.into_iter().next().unwrap(),
        _ => ValueType::one_of(deduped),
    }
}

/// `try`'s own `dynamic_output`: `body`'s own output on success, or (on failure)
/// whichever matching `catch` clause's own body ran, or `Value::Empty` if there are
/// no catch clauses at all (`fn r#try`'s own `clauses.is_empty()` arm) -- so the real
/// output is the union of `body`'s type, every catch clause's own body's type, and
/// `Empty` only when there are no catch clauses at all. Mirrors `parse_catches`'s own
/// structural parsing of the flat `[body, "catch", filter?, block, "catch", ...]`
/// argument shape, treating the argument right after each literal "catch" as the
/// block directly when it's unresolved (the common case: a closure *literal* block,
/// which never resolves via `value_def_to_argument_value` -- see that function's own
/// doc comment) or already known to be a `Command`, and as a filter (with the block
/// one position further on) only when it's known to be something else. Bails to
/// `Unknown` the moment the shape doesn't match what `parse_catches` itself expects,
/// or any clause's own body doesn't resolve to a known `Command` -- same "never a
/// false positive" rule as `if_dynamic_output`.
fn try_dynamic_output(
    _receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    if arguments.is_empty() {
        return Ok(Unknown);
    }

    let body_type = match &arguments[0].value {
        ArgumentValue::Value(Value::Command(cmd)) => cmd.output_type(&Unknown),
        _ => None,
    };
    let Some(body_type) = body_type else {
        return Ok(Unknown);
    };

    let rest = &arguments[1..];
    if rest.is_empty() {
        return Ok(Known(union_types(vec![body_type, ValueType::Empty])));
    }

    let mut types = vec![body_type];
    let mut i = 0;
    while i < rest.len() {
        let is_catch_keyword =
            matches!(&rest[i].value, ArgumentValue::Value(Value::String(s)) if s.as_str() == "catch");
        if !is_catch_keyword {
            return Ok(Unknown);
        }
        i += 1;
        if i >= rest.len() {
            return Ok(Unknown);
        }

        let is_known_command = matches!(
            &rest[i].value,
            ArgumentValue::Value(Value::Command(_)) | ArgumentValue::Type(ValueType::Command)
        );
        let is_unresolved = matches!(&rest[i].value, ArgumentValue::Unknown);
        let block_idx = if is_known_command || is_unresolved {
            i
        } else {
            // A known, non-Command value right after "catch" is a real filter --
            // the block is one position further on.
            i + 1
        };
        if block_idx >= rest.len() {
            return Ok(Unknown);
        }

        match &rest[block_idx].value {
            ArgumentValue::Value(Value::Command(cmd)) => match cmd.output_type(&Unknown) {
                Some(t) => types.push(t),
                None => return Ok(Unknown),
            },
            _ => return Ok(Unknown),
        }
        i = block_idx + 1;
    }

    Ok(Known(union_types(types)))
}

#[signature(
    control.r#try,
    condition = true,
    dynamic_output = try_dynamic_output,
    short = "Execute a command, recovering from any error it produces.",
    long = "If `body` fails, execution of `body` stops at the failing statement. Zero or",
    long = "more `catch <filter>? {...}` clauses may follow `body`, each the literal word",
    long = "`catch`, an optional filter (a string, glob, or regex -- anything implementing",
    long = "`__is__`, same as `like`/`=~`/match's `is` arm), and a block.",
    long = "",
    long = "On failure, clauses are tried in order; the first one whose filter matches the",
    long = "error's `type` field (see below) -- or that has no filter at all -- runs, and",
    long = "the rest are skipped. Its block receives a struct describing the error as its",
    long = "single unnamed argument: `message` (the error text), `type` (the internal error",
    long = "variant's name, e.g. `IOError`, or a custom type set via `throw`), and",
    long = "`command` (the name of the command that failed, if known -- empty otherwise).",
    long = "",
    long = "If no clause's filter matches, the error propagates normally, exactly as if",
    long = "`try` had no catch clauses of its own. With no catch clauses at all, an error",
    long = "is recovered from silently -- execution continues normally with whatever comes",
    long = "after `try`.",
    long = "",
    long = "If `body` returns a stream, `try` reads it, into a table of its rows as they are",
    long = "(nothing in them is materialized), so an error only found while reading it is",
    long = "caught too. A stream nested inside a value `body` returns is not read.",
    example = "try {",
    example = "  $risky.command",
    example = "} catch {",
    example = "  |$error| echo (\"Recovered: {}\".format($error.message))",
    example = "}",
    example = "try {",
    example = "  $risky.command",
    example = "} catch ^(Serde) {",
    example = "  |$e| echo (\"Serialization error: {}\".format($e.message))",
    example = "} catch Dns* {",
    example = "  |$e| echo (\"DNS error: {}\".format($e.message))",
    example = "}",
    example = "# try/catch is real grammar in expression mode too, with the exact same syntax",
    example = "# -- except a glob filter like Dns* above needs $(...) there, since glob literals",
    example = "# only parse in command mode",
    example = "assert (try {",
    example = "    throw(\"DnsTimeout\", \"no response\")",
    example = "} catch ^(Serde) {",
    example = "    |$e| \"serde\"",
    example = "} catch $(Dns*) {",
    example = "    |$e| \"dns\"",
    example = "} == \"dns\")",
)]
pub struct Try {
    #[description("the command to attempt.")]
    body: Command,
    #[unnamed()]
    #[description(
        "zero or more `catch <filter>? {...}` clauses: the literal word `catch`, an optional filter pattern, and a block to run if that filter matches the error's `type` (or always, if no filter is given)."
    )]
    catches: Vec<Value>,
}

struct CatchClause {
    filter: Option<Value>,
    body: Command,
}

/// `catches` is a flat list because a command's own argument list has no way to group
/// repeated clauses -- each clause is the literal word "catch", an optional filter
/// value, and a block, one after another. Validated up front (before `body` even
/// runs) so a malformed catch clause errors immediately rather than only once it's
/// actually needed.
fn parse_catches(raw: Vec<Value>) -> CrushResult<Vec<CatchClause>> {
    let mut clauses = Vec::new();
    let mut iter = raw.into_iter();
    while let Some(kw) = iter.next() {
        match &kw {
            Value::String(s) if s.as_str() == "catch" => {}
            v => {
                return command_error(format!(
                    "Expected the word `catch`, got `{}`. Did you misspell catch?",
                    v
                ));
            }
        }
        match iter.next() {
            None => return command_error("`catch` requires a block."),
            Some(Value::Command(body)) => clauses.push(CatchClause { filter: None, body }),
            Some(filter) => match iter.next() {
                Some(Value::Command(body)) => clauses.push(CatchClause {
                    filter: Some(filter),
                    body,
                }),
                Some(v) => {
                    return command_error(format!(
                        "Expected a block after catch's filter, got `{}`.",
                        v
                    ));
                }
                None => return command_error("`catch` with a filter also requires a block."),
            },
        }
    }
    Ok(clauses)
}

fn eval_catch(
    catch: Command,
    err: &CrushError,
    context: &CommandContext,
) -> CrushResult<()> {
    let catch_env = context
        .scope
        .create_child(&context.scope, ScopeType::Conditional);
    let arguments = vec![Argument::unnamed(Value::from(err), &context.source)];
    catch.eval(
        context
            .empty()
            .with_scope(catch_env)
            .with_output(context.output.clone())
            .with_args(arguments, None),
    )
}

fn r#try(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Try = Try::parse(context.remove_arguments(), &context.global_state.printer())?;
    let clauses = parse_catches(cfg.catches)?;

    let body_env = context
        .scope
        .create_child(&context.scope, ScopeType::Conditional);
    // Captured through `try`'s own pipe() rather than handed straight through to
    // `context.output`: `try`'s entire point is to catch any error the body produces,
    // including one only discoverable once a streamed result is actually read (e.g.
    // `uniq` sends its output stream successfully, then only discovers a non-hashable
    // value once it reads a row) -- see GlobalState::recv_job_result's and
    // TableInputStream::recv's doc comments for why that can happen at all. Nothing else
    // is guaranteed to ever read this result to find that out, so `try`, whose whole job
    // is to know whether the body failed, has to be the one to do it: reading a stream
    // result below (`Value::read_stream`) forces exactly that read, surfacing a real
    // trailing error instead of `try` wrongly declaring success just because the body
    // handed back a stream handle. The stream is only read, its rows kept as they are,
    // not materialized: a class or an instance in a row is an ordinary thing for a body
    // to return. Only a stream the body returns itself is read; one nested inside a
    // returned value (a list of streams, say) is not, since reading it would mean
    // copying the value around it. Any other result is passed on as it is, the same
    // value, not a copy.
    let (sender, receiver) = pipe();
    let body_result = cfg
        .body
        .eval(context.empty().with_scope(body_env).with_output(sender))
        .and_then(|()| receiver.recv())
        .and_then(|v| v.read_stream());

    let err = match body_result {
        Ok(v) => return context.output.send(v),
        Err(e) => e,
    };

    if clauses.is_empty() {
        // No catch clauses at all behaves as if a single catch-all one had been given:
        // the error is recovered from silently, and Empty is sent since body never got
        // to send anything of its own.
        return context.output.send(Value::Empty);
    }

    let error_type = Value::from(err.error_type().type_name());
    for clause in clauses {
        let matched = match &clause.filter {
            None => true,
            Some(filter) => filter.is(&error_type, &context)?,
        };
        if matched {
            return eval_catch(clause.body, &err, &context);
        }
    }

    // No clause's filter matched -- propagate the original error, exactly as if this
    // try had no catch clauses that could ever apply to it.
    Err(err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::argument::SwitchStyle;
    use crate::lang::ast::source::{Source, SourceType};
    use crate::lang::value::value_type::ValueTypeExt;
    use std::sync::Arc;

    fn string_method(name: &str) -> Value {
        Value::Command(ValueType::String.fields().get(name).unwrap().clone())
    }

    fn unnamed_arg(value: ArgumentValue) -> ValidationArgument {
        ValidationArgument {
            argument_type: None,
            switch_style: SwitchStyle::None,
            value,
            source: Source::new(SourceType::Input, Arc::from("")),
        }
    }

    fn command_arg(name: &str) -> ValidationArgument {
        unnamed_arg(ArgumentValue::Value(string_method(name)))
    }

    fn catch_keyword() -> ValidationArgument {
        unnamed_arg(ArgumentValue::Value(Value::from("catch")))
    }

    #[test]
    fn no_catch_clauses_unions_body_and_empty() {
        let args = vec![command_arg("len")];
        match try_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Known(ValueType::OneOf(types)) => {
                assert!(types.iter().any(|t| *t == ValueType::Integer));
                assert!(types.iter().any(|t| *t == ValueType::Empty));
                assert_eq!(types.len(), 2);
            }
            other => panic!("expected a two-way OneOf, got {:?}", other),
        }
    }

    #[test]
    fn a_filterless_catch_clause_unions_with_body() {
        // try { ... } catch { ... } -- the argument right after "catch" is the
        // block itself, no filter in between.
        let args = vec![command_arg("len"), catch_keyword(), command_arg("upper")];
        match try_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Known(ValueType::OneOf(types)) => {
                assert!(types.iter().any(|t| *t == ValueType::Integer));
                assert!(types.iter().any(|t| *t == ValueType::String));
                assert_eq!(types.len(), 2);
            }
            other => panic!("expected a two-way OneOf, got {:?}", other),
        }
    }

    #[test]
    fn a_filtered_catch_clause_skips_the_filter_to_find_the_block() {
        // try { ... } catch <filter> { ... } -- a known, non-Command value right
        // after "catch" is a real filter, so the block is one position further on.
        let args = vec![
            command_arg("len"),
            catch_keyword(),
            unnamed_arg(ArgumentValue::Value(Value::from("SomeErrorType"))),
            command_arg("upper"),
        ];
        match try_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Known(ValueType::OneOf(types)) => {
                assert!(types.iter().any(|t| *t == ValueType::Integer));
                assert!(types.iter().any(|t| *t == ValueType::String));
                assert_eq!(types.len(), 2);
            }
            other => panic!("expected a two-way OneOf, got {:?}", other),
        }
    }

    #[test]
    fn multiple_catch_clauses_all_contribute() {
        let args = vec![
            command_arg("len"),
            catch_keyword(),
            command_arg("upper"),
            catch_keyword(),
            command_arg("lower"),
        ];
        match try_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Known(ValueType::OneOf(types)) => {
                assert!(types.iter().any(|t| *t == ValueType::Integer));
                assert!(types.iter().any(|t| *t == ValueType::String));
                assert_eq!(types.len(), 2);
            }
            other => panic!("expected a two-way OneOf, got {:?}", other),
        }
    }

    #[test]
    fn everything_agreeing_collapses_to_one_type() {
        let args = vec![command_arg("upper"), catch_keyword(), command_arg("lower")];
        match try_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Known(ValueType::String) => {}
            other => panic!("expected Known(String), got {:?}", other),
        }
    }

    #[test]
    fn body_unresolved_is_unknown() {
        let args = vec![unnamed_arg(ArgumentValue::Unknown)];
        match try_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Unknown => {}
            other => panic!("expected Unknown, got {:?}", other),
        }
    }

    #[test]
    fn a_malformed_shape_is_unknown_not_a_guess() {
        // Second argument isn't the literal "catch" at all.
        let args = vec![command_arg("len"), command_arg("upper")];
        match try_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Unknown => {}
            other => panic!("expected Unknown, got {:?}", other),
        }
    }
}
