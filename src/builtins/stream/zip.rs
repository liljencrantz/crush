use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::command::{OutputType, PipeInputType};
use crate::lang::data::table::ColumnVec;
use crate::lang::data::table::ColumnType;
use crate::lang::errors::CrushResult;
use crate::lang::state::contexts::CommandContext;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use signature::signature;

/// Whether `t` is a type `Value::stream()` can actually turn into a `Stream` --
/// the three obvious table-shaped variants, plus the same five "also streamable"
/// types `crush-lang/src/validate/checks.rs`'s own `is_extra_streamable` names (not reused
/// directly since that one is private to its own module and specific to pipe-input
/// resolution, not argument checking).
fn is_streamable(t: &ValueType) -> bool {
    matches!(
        t,
        ValueType::TableInputStream(_)
            | ValueType::TableOutputStream(_)
            | ValueType::Table(_)
            | ValueType::List(_)
            | ValueType::Dict(_, _)
            | ValueType::Struct
            | ValueType::Scope
            | ValueType::Glob
    )
}

/// A stream argument's own statically-known column list, if the argument's type is
/// one of the three table-shaped variants specifically (the only ones `zip` actually
/// knows how to compute an output schema from -- the other "also streamable" types
/// don't carry column metadata at the type level at all).
fn table_columns(value: &ArgumentValue) -> Option<Vec<ColumnType>> {
    let t = match value {
        ArgumentValue::Type(t) => t.clone(),
        ArgumentValue::Value(v) => v.value_type(),
        ArgumentValue::Unknown => return None,
    };
    match t {
        ValueType::TableInputStream(c) | ValueType::TableOutputStream(c) | ValueType::Table(c) => {
            Some(c)
        }
        _ => None,
    }
}

/// Checks `zip`'s own `first`/`second` arguments ahead of time: each must be a
/// streamable type when its own type is statically known (mirroring the runtime's
/// own `.stream(...)` call, which fails on anything else), and computes the real,
/// combined, deduplicated output schema once both sides' column lists are known --
/// same shape as `union`'s own `dynamic_output`.
fn zip_dynamic_output(
    _receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let mut columns: Vec<ColumnType> = Vec::new();
    let mut all_known = true;
    for arg in arguments {
        if let Some(t) = match &arg.value {
            ArgumentValue::Value(v) => Some(v.value_type()),
            ArgumentValue::Type(t) => Some(t.clone()),
            ArgumentValue::Unknown => None,
        } {
            if !is_streamable(&t) {
                return arg.error(format!(
                    "Expected a streamable value, got a value of type `{}`.",
                    t
                ));
            }
        }
        match table_columns(&arg.value) {
            Some(mut c) => columns.append(&mut c),
            None => all_known = false,
        }
    }

    if all_known && !columns.is_empty() {
        Ok(OutputType::Known(ValueType::TableInputStream(
            columns.as_slice().deduplicate_names(),
        )))
    } else {
        Ok(OutputType::Unknown)
    }
}

#[signature(
    stream.zip,
    can_block = true,
    output = OutputType::Unknown,
    dynamic_output = zip_dynamic_output,
    short = "Combine two streams of data into one containing one row of each input stream in each row of output.",
    long = "If the two streams have different numbers of rows, the longer stream will be truncated to the length of the shorter one.",
    example = "# Prepend an index column to the output of the files command",
    example = "zip $(seq) $(files)"
)]
pub struct Zip {
    #[description("the first stream.")]
    first: Value,
    #[description("the second stream.")]
    second: Value,
}

pub fn zip(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Zip::parse(context.remove_arguments(), &context.global_state.printer())?;
    let mut output_type = Vec::new();
    let mut first = cfg.first.stream(context.command_handle())?;
    let mut second = cfg.second.stream(context.command_handle())?;
    output_type.append(&mut first.types().to_vec());
    output_type.append(&mut second.types().to_vec());
    let output_type = output_type.as_slice().deduplicate_names();
    let output = context.initialize_output(&output_type)?;
    while let (Some(mut row1), Some(row2)) = (first.next_row()?, second.next_row()?) {
        row1.append(&mut Vec::from(row2));
        output.send(row1)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::argument::SwitchStyle;
    use crate::lang::ast::source::{Source, SourceType};
    use std::sync::Arc;

    fn columns_a() -> Vec<ColumnType> {
        vec![ColumnType::new_from_string(
            "value".to_string(),
            ValueType::Integer,
            "".to_string(),
        )]
    }

    fn columns_b() -> Vec<ColumnType> {
        vec![ColumnType::new_from_string(
            "file".to_string(),
            ValueType::String,
            "".to_string(),
        )]
    }

    fn typed_arg(t: ValueType) -> ValidationArgument {
        ValidationArgument {
            argument_type: None,
            switch_style: SwitchStyle::None,
            value: ArgumentValue::Type(t),
            source: Source::new(SourceType::Input, Arc::from("")),
        }
    }

    fn unknown_arg() -> ValidationArgument {
        ValidationArgument {
            argument_type: None,
            switch_style: SwitchStyle::None,
            value: ArgumentValue::Unknown,
            source: Source::new(SourceType::Input, Arc::from("")),
        }
    }

    #[test]
    fn errors_on_a_non_streamable_argument() {
        let args = vec![
            typed_arg(ValueType::Integer),
            typed_arg(ValueType::TableInputStream(columns_b())),
        ];
        assert!(zip_dynamic_output(None, PipeInputType::None, &args).is_err());
    }

    #[test]
    fn known_sides_give_a_combined_known_output() {
        let args = vec![
            typed_arg(ValueType::TableInputStream(columns_a())),
            typed_arg(ValueType::TableInputStream(columns_b())),
        ];
        match zip_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Known(ValueType::TableInputStream(c)) => assert_eq!(c.len(), 2),
            other => panic!("expected Known(TableInputStream), got {:?}", other),
        }
    }

    #[test]
    fn an_unresolved_side_is_unknown_not_an_error() {
        let args = vec![typed_arg(ValueType::TableInputStream(columns_a())), unknown_arg()];
        match zip_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Unknown => {}
            other => panic!("expected Unknown, got {:?}", other),
        }
    }

    #[test]
    fn extra_streamable_types_are_accepted_but_not_combined() {
        let args = vec![
            typed_arg(ValueType::List(Box::new(ValueType::Integer))),
            typed_arg(ValueType::TableInputStream(columns_b())),
        ];
        match zip_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Unknown => {}
            other => panic!("expected Unknown (a List has no column metadata), got {:?}", other),
        }
    }
}
