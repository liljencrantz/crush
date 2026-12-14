use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::command::OutputType::{Known, Unknown};
use crate::lang::command::{Command, OutputType, PipeInputType};
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::ScopeType;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use signature::signature;

/// `if`'s own `dynamic_output`: both `true_clause` and `false_clause` (or, absent a
/// `false_clause`, the literal `Value::Empty` `fn r#if` sends in that case) run with
/// a fresh, empty pipe as their own input (`context.empty()`, not `if`'s own
/// `_input`), so the real output is the union of both branches' own output types --
/// never just one, since which branch actually runs depends on `condition`'s real,
/// runtime value, which this doesn't attempt to narrow even when `condition` is a
/// literal (always safe, never a false positive, just occasionally less precise
/// than it could be).
fn if_dynamic_output(
    _receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    // The `if (...) {...} else {...}` syntax sugar desugars to a positional call
    // whose arguments are [condition, true_clause, "else", false_clause] when an
    // `else` is present at all -- "else" itself lands as a real, third positional
    // argument (matching `r#else: String`), not skipped, so `false_clause` is at
    // position 3, not 2 (see `Node::if_expr`, `crush-lang/src/ast/node.rs`).
    let mut seen_unnamed = 0usize;
    let mut true_clause_type: Option<ValueType> = None;
    let mut has_true_clause = false;
    let mut false_clause_type: Option<ValueType> = Some(ValueType::Empty);

    for arg in arguments {
        let name = match &arg.argument_type {
            Some(name) => name.clone(),
            None => {
                let name = match seen_unnamed {
                    0 => "condition",
                    1 => "true_clause",
                    2 => "else",
                    _ => "false_clause",
                }
                .to_string();
                seen_unnamed += 1;
                name
            }
        };
        match name.as_str() {
            "true_clause" => {
                has_true_clause = true;
                true_clause_type = match &arg.value {
                    ArgumentValue::Value(Value::Command(cmd)) => cmd.output_type(&Unknown),
                    _ => None,
                };
            }
            "false_clause" => {
                false_clause_type = match &arg.value {
                    ArgumentValue::Value(Value::Command(cmd)) => cmd.output_type(&Unknown),
                    _ => None,
                };
            }
            _ => {}
        }
    }

    if !has_true_clause {
        return Ok(Unknown);
    }
    Ok(match (true_clause_type, false_clause_type) {
        (Some(t), Some(f)) if t == f => Known(t),
        (Some(t), Some(f)) => Known(ValueType::one_of(vec![t, f])),
        _ => Unknown,
    })
}

#[signature(
    control.r#if,
    condition = true,
    dynamic_output = if_dynamic_output,
    short = "Conditionally execute a command once.",
    example = "$a := 12",
    example = "if ($a > 10) {",
    example = "  echo big",
    example = "} else {",
    example = "  echo small",
    example = "}",
    example = "# if is real grammar in expression mode too, with the exact same syntax",
    example = "assert (if $a > 10 { \"big\" } else { \"small\" } == \"big\")",
)]
pub struct If {
    #[description("the condition to filter on.")]
    condition: bool,
    #[description("the command to invoke if the condition is true.")]
    true_clause: Command,
    #[default("else")]
    #[values("else")]
    r#else: String,
    #[description("the (optional) command to invoke if the condition is false.")]
    false_clause: Option<Command>,
}

fn r#if(mut context: CommandContext) -> CrushResult<()> {
    let cfg: If = If::parse(context.remove_arguments(), &context.global_state.printer())?;

    if cfg.condition {
        let env = context
            .scope
            .create_child(&context.scope, ScopeType::Conditional);
        cfg.true_clause
            .eval(context.empty().with_scope(env).with_output(context.output))
    } else {
        match (cfg.false_clause, cfg.r#else.as_str()) {
            (None, "else") => context.output.send(Value::Empty),
            (Some(v), "else") => {
                let env = context
                    .scope
                    .create_child(&context.scope, ScopeType::Conditional);
                v.eval(context.empty().with_scope(env).with_output(context.output))
            }
            (_, s) => command_error(format!("Unknown clause `{}`. Did you misspell else?", s)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::argument::SwitchStyle;
    use crate::lang::ast::source::{Source, SourceType};
    use crate::lang::value::value_type::ValueTypeExt;
    use std::sync::Arc;

    // `string.len` (`Known(ValueType::Integer)`) and `string.upper`
    // (`Known(ValueType::String)`) -- two real, statically-typed builtins, used as
    // stand-in `true_clause`/`false_clause` values. A real closure *literal*
    // (`{1}`/`{"two"}`, as `if` almost always takes in practice) can't be used here:
    // `value_def_to_argument_value` only ever converts a `ValueDefinition::Value`/
    // `Bound` node, never a raw, unevaluated `ClosureDefinition` -- so `if`'s own
    // `dynamic_output` only ever sees `ArgumentValue::Unknown` for one written the
    // ordinary way, same limitation as `timeout_dynamic_output` before it. This
    // verifies the logic directly instead.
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

    #[test]
    fn if_with_no_else_unions_true_clause_and_empty() {
        let args = vec![
            unnamed_arg(ArgumentValue::Type(ValueType::Bool)),
            unnamed_arg(ArgumentValue::Value(string_method("len"))),
        ];
        match if_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Known(ValueType::OneOf(types)) => {
                assert!(types.iter().any(|t| *t == ValueType::Integer));
                assert!(types.iter().any(|t| *t == ValueType::Empty));
                assert_eq!(types.len(), 2);
            }
            other => panic!("expected a two-way OneOf, got {:?}", other),
        }
    }

    #[test]
    fn if_with_else_unions_both_branches() {
        let args = vec![
            unnamed_arg(ArgumentValue::Type(ValueType::Bool)),
            unnamed_arg(ArgumentValue::Value(string_method("len"))),
            unnamed_arg(ArgumentValue::Value(Value::from("else"))),
            unnamed_arg(ArgumentValue::Value(string_method("upper"))),
        ];
        match if_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Known(ValueType::OneOf(types)) => {
                assert!(types.iter().any(|t| *t == ValueType::Integer));
                assert!(types.iter().any(|t| *t == ValueType::String));
                assert_eq!(types.len(), 2);
            }
            other => panic!("expected a two-way OneOf, got {:?}", other),
        }
    }

    #[test]
    fn if_collapses_to_a_single_type_when_both_branches_agree() {
        let args = vec![
            unnamed_arg(ArgumentValue::Type(ValueType::Bool)),
            unnamed_arg(ArgumentValue::Value(string_method("len"))),
            unnamed_arg(ArgumentValue::Value(Value::from("else"))),
            unnamed_arg(ArgumentValue::Value(string_method("len"))),
        ];
        match if_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Known(ValueType::Integer) => {}
            other => panic!("expected Known(Integer), got {:?}", other),
        }
    }

    #[test]
    fn if_is_unknown_when_a_branch_is_unresolved() {
        let args = vec![
            unnamed_arg(ArgumentValue::Type(ValueType::Bool)),
            unnamed_arg(ArgumentValue::Unknown),
        ];
        match if_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Unknown => {}
            other => panic!("expected Unknown, got {:?}", other),
        }
    }
}
